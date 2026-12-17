//! End-to-end tests of the sync engine against a stand-in for the official
//! CLI (`fake_proton_drive.py`), which keeps "Drive" in a local directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use pds_core::cli::Cancel;
use pds_core::config::{Config, Direction, Pair};
use pds_core::engine::{self, RunLock, RunResult};
use pds_core::history;

struct World {
    root: PathBuf,
    config: Config,
    log: Mutex<Vec<String>>,
}

impl World {
    fn new(tag: &str) -> World {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "pds-engine-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        for dir in ["remote/my-files", "ctl", "state", "local", "trash"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let root = root.canonicalize().unwrap();
        // One shared wrapper script, written once before any test starts a
        // process: writing an executable while another thread forks makes
        // exec fail with "Text file busy". Each world reaches it through its
        // own symlink, and the script finds the world from that path.
        static WRAPPER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        let shared = WRAPPER.get_or_init(|| {
            let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_proton_drive.py");
            let path = std::env::temp_dir().join(format!("pds-engine-wrapper-{}", std::process::id()));
            pds_core::util::write_executable(
                &path,
                &format!(
                    "#!/bin/sh\nd=$(dirname \"$0\")\nFAKE_REMOTE=\"$d/remote\" FAKE_CTL=\"$d/ctl\" exec python3 -I '{}' \"$@\"\n",
                    fake.display()
                ),
            )
            .unwrap();
            path
        });
        let wrapper = root.join("proton-drive");
        std::os::unix::fs::symlink(shared, &wrapper).unwrap();
        let config = Config {
            cli_path: wrapper.display().to_string(),
            pairs: vec![Pair {
                id: "default".into(),
                local: root.join("local").display().to_string(),
                ..Pair::default()
            }],
            // what a sync removes never goes to the trash of whoever runs the tests
            trash_home: Some(root.join("trash")),
            ..Config::default()
        };
        World { root, config, log: Mutex::new(Vec::new()) }
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn remote(&self, rel: &str) -> PathBuf {
        self.root.join("remote/my-files").join(rel)
    }

    fn local(&self, rel: &str) -> PathBuf {
        self.root.join("local").join(rel)
    }

    fn put(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(path: PathBuf) -> String {
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    fn ctl(&self, name: &str, text: &str) {
        fs::write(self.root.join("ctl").join(name), text).unwrap();
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.root.join("ctl/calls")).unwrap_or_default()
    }

    fn status(&self) -> String {
        fs::read_to_string(self.state().join("status")).unwrap_or_default().trim().to_string()
    }

    fn run(&self) -> RunResult {
        let log = |msg: &str| self.log.lock().unwrap().push(msg.to_string());
        engine::run(&self.config, &self.state(), None, false, false, &Cancel::new(), &log)
    }

    /// Runs and returns the outcome of the only pair.
    fn run_one(&self) -> engine::PairOutcome {
        match self.run() {
            RunResult::Done(mut outcomes) => {
                assert_eq!(outcomes.len(), 1, "{:?}", self.log.lock().unwrap());
                outcomes.remove(0)
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    fn log_text(&self) -> String {
        self.log.lock().unwrap().join("\n")
    }

    /// Makes the next run see files written from now on as changed, whatever
    /// the clock's resolution.
    fn tick() {
        std::thread::sleep(std::time::Duration::from_millis(1100));
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

#[test]
fn first_run_downloads_everything_and_uploads_nothing() {
    let w = World::new("first");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/deep/b.txt"), "beta");
    World::put(w.remote("top.txt"), "top");
    fs::create_dir_all(w.remote("EmptyRemote")).unwrap();

    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert_eq!(outcome.downloaded, 3);
    assert_eq!(outcome.uploaded, 0);
    assert_eq!(World::read(w.local("Docs/deep/b.txt")), "beta");
    assert_eq!(World::read(w.local("top.txt")), "top");
    assert!(w.local("EmptyRemote").is_dir());
    assert!(!w.calls().contains("upload"), "{}", w.calls());
    assert!(w.log_text().contains("first run"));
    assert!(!w.state().join("round-progress").exists() && !w.state().join("round.json").exists());

    assert_eq!(w.status(), "synced");
    assert_eq!(World::read(w.state().join("root")).trim(), w.local("").display().to_string().trim_end_matches('/'));
    assert!(w.state().join("last-success").exists());
    assert!(w.state().join("synced-until").exists());
    assert!(!w.state().join("download-in-progress").exists());
    assert!(!w.state().join("progress.json").exists());
    assert!(!w.state().join("staging").exists());

    let entries = history::load(&w.state());
    assert_eq!(entries.len(), 1);
    assert!(entries[0].ok && entries[0].downloaded == 3);
}

#[test]
fn later_runs_upload_local_changes_and_fetch_new_remote_files() {
    let w = World::new("second");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/keep.txt"), "remote keep");
    { let o = w.run_one(); assert!(o.ok, "{o:?}\n{}", w.log_text()); }
    World::tick();

    World::put(w.local("Docs/a.txt"), "alpha edited locally"); // changed file -> new revision
    World::put(w.local("Docs/new.txt"), "new local");
    World::put(w.local("Fresh/x.txt"), "x");
    fs::create_dir_all(w.local("EmptyLocal")).unwrap();
    World::put(w.local("Docs/draft.tmp"), "never uploaded");
    World::put(w.local("Docs/.~lock.a.odt#"), "never uploaded");
    std::os::unix::fs::symlink("/etc/hostname", w.local("Docs/link")).unwrap();
    World::put(w.remote("Docs/from-remote.txt"), "new on drive");
    // Changed on Drive only, before the sync that first remembers which item
    // is which: which copy is the newer one is not known, and nothing is
    // pulled over the copy here (see a_file_edited_on_drive_is_fetched_… for later).
    World::put(w.remote("Docs/keep.txt"), "remote keep v2");

    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/a.txt")), "alpha edited locally");
    assert_eq!(World::read(w.remote("Docs/new.txt")), "new local");
    assert_eq!(World::read(w.remote("Fresh/x.txt")), "x");
    assert!(w.remote("EmptyLocal").is_dir());
    assert!(!w.remote("Docs/draft.tmp").exists());
    assert!(!w.remote("Docs/.~lock.a.odt#").exists());
    assert!(!w.remote("Docs/link").exists());
    assert_eq!(World::read(w.local("Docs/from-remote.txt")), "new on drive");
    assert_eq!(World::read(w.local("Docs/keep.txt")), "remote keep", "existing local files are not overwritten when it is not known which is newer");
    assert!(outcome.uploaded >= 3);
    assert!(!w.state().join("staging").exists());

    // the Activity page lists what was synced, newest first
    let recent = pds_core::recent::load(&w.state());
    let find = |rel: &str| recent.iter().find(|i| i.path == w.local(rel)).cloned();
    let fetched = find("Docs/from-remote.txt").expect("downloaded file listed");
    assert!(!fetched.uploaded && fetched.size == 12 && fetched.remote == "/my-files/Docs/from-remote.txt");
    for rel in ["Docs/a.txt", "Docs/new.txt", "Fresh/x.txt"] {
        assert!(find(rel).is_some_and(|i| i.uploaded), "{rel} in {recent:?}");
    }
    // keep.txt is listed from the first run, when it was downloaded
    assert!(find("Docs/keep.txt").is_some_and(|i| !i.uploaded && i.time < fetched.time + 1));
    for rel in ["Docs/draft.tmp", "Docs/.~lock.a.odt#", "Docs/link"] {
        assert!(find(rel).is_none(), "{rel} must not be listed");
    }

    // nothing changed: nothing is uploaded again
    World::tick();
    let before = w.calls().matches("filesystem upload").count();
    let outcome = w.run_one();
    assert!(outcome.ok);
    assert_eq!(outcome.uploaded, 0, "{}", w.log_text());
    assert_eq!(w.calls().matches("filesystem upload").count(), before);
}

#[test]
fn a_killed_download_is_verified_before_anything_is_uploaded() {
    let w = World::new("killed");
    World::put(w.remote("Docs/big.bin"), "0123456789");
    World::put(w.remote("Docs/fine.txt"), "fine");
    { let o = w.run_one(); assert!(o.ok, "{o:?}\n{}", w.log_text()); }
    World::tick();

    // a run was killed while writing big.bin: marker left, file truncated
    World::put(w.local("Docs/big.bin"), "01234");
    World::put(w.local("Docs/local-only.txt"), "mine");
    fs::write(w.state().join("download-in-progress"), "").unwrap();

    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert!(w.log_text().contains("setting aside file that differs from Drive: Docs/big.bin"), "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/big.bin")), "0123456789", "the truncated copy must not reach Drive");
    assert_eq!(World::read(w.local("Docs/big.bin")), "0123456789", "the file is downloaded again");
    assert_eq!(World::read(w.remote("Docs/local-only.txt")), "mine");
    assert!(!w.state().join("download-in-progress").exists());

    // the truncated copy is kept in quarantine
    let quarantined: Vec<PathBuf> = fs::read_dir(w.state().join("quarantine"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join("Docs/big.bin"))
        .collect();
    assert_eq!(quarantined.len(), 1);
    assert_eq!(World::read(quarantined[0].clone()), "01234");
}

#[test]
fn a_failed_item_blocks_uploads_until_a_clean_download() {
    let w = World::new("failed");
    World::put(w.remote("Good/a.txt"), "aaaa");
    World::put(w.remote("Bad/b.txt"), "bbbbbbbb");
    World::put(w.local("Local/mine.txt"), "mine"); // not a first run: local has content
    w.ctl("fail-download", "Bad\n");

    let outcome = w.run_one();
    assert!(!outcome.ok);
    assert!(outcome.errors.iter().any(|e| e.starts_with("download Bad:")), "{:?}", outcome.errors);
    assert_eq!(w.status(), "failed");
    assert_eq!(World::read(w.local("Good/a.txt")), "aaaa");
    assert!(!w.local("Bad/b.txt").exists(), "the truncated file is set aside: {}", w.log_text());
    assert!(!w.calls().contains("filesystem upload"), "nothing is uploaded after an unclean download");
    assert!(!w.remote("Local/mine.txt").exists());
    assert!(!w.state().join("download-in-progress").exists(), "verified, so the marker is gone");
    assert!(!w.state().join("last-success").exists());
    let entries = history::load(&w.state());
    assert!(!entries[0].ok && !entries[0].errors.is_empty());

    w.ctl("fail-download", "");
    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert_eq!(World::read(w.local("Bad/b.txt")), "bbbbbbbb");
    assert_eq!(World::read(w.remote("Local/mine.txt")), "mine");
    assert_eq!(w.status(), "synced");
}

#[test]
fn an_unverifiable_failure_keeps_the_marker_for_the_next_run() {
    let w = World::new("pending");
    World::put(w.remote("Bad/b.txt"), "bbbbbbbb");
    World::put(w.local("Local/mine.txt"), "mine");
    w.ctl("fail-download", "Bad\n");
    // the marker is written by the engine; make verification impossible by
    // signing out right after the failed download would be awkward to time,
    // so run once, then put the truncated file and the marker back by hand
    assert!(!w.run_one().ok);
    World::put(w.local("Bad/b.txt"), "bbbb");
    let since = pds_core::util::now_secs() - 5;
    fs::write(w.state().join("download-in-progress"), format!("[{{\"name\":\"Bad\",\"since\":{since}}}]")).unwrap();
    // date the marker in the future, so that nothing is suspect by the
    // "written shortly before the run was killed" rule: only the recorded item counts
    pds_core::util::touch_at(&w.state().join("download-in-progress"), since + 10_000).unwrap();
    w.ctl("fail-download", "");

    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert_eq!(World::read(w.local("Bad/b.txt")), "bbbbbbbb");
    assert_eq!(World::read(w.remote("Bad/b.txt")), "bbbbbbbb");
}

#[test]
fn an_expired_session_fails_without_touching_anything() {
    let w = World::new("auth");
    World::put(w.local("mine.txt"), "mine");
    w.ctl("not-logged-in", "");
    let outcome = w.run_one();
    assert!(!outcome.ok && outcome.auth_expired, "{outcome:?}");
    assert_eq!(w.status(), "failed");
    assert!(outcome.errors[0].contains("Not signed in"), "{:?}", outcome.errors);
    assert!(!w.calls().contains("upload"));
}

#[test]
fn excludes_and_directions() {
    let w = World::new("excl");
    World::put(w.remote("Docs/a.txt"), "a");
    World::put(w.remote("Skipped/s.txt"), "s");
    let mut w = w;
    w.config.pairs[0].exclude = vec!["Skip*".into(), "node_modules".into()];
    { let o = w.run_one(); assert!(o.ok, "{o:?}\n{}", w.log_text()); }
    assert!(w.local("Docs/a.txt").exists());
    assert!(!w.local("Skipped").exists());
    World::tick();

    World::put(w.local("Docs/node_modules/x/y.js"), "y");
    World::put(w.local("Docs/src/main.js"), "m");
    World::put(w.local("Skip-me.txt"), "no");
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/src/main.js")), "m");
    assert!(!w.remote("Docs/node_modules").exists());
    assert!(!w.remote("Skip-me.txt").exists());
    World::tick();

    // download-only: local changes stay local
    w.config.pairs[0].direction = Direction::DownloadOnly;
    World::put(w.local("Docs/only-local.txt"), "l");
    World::put(w.remote("Docs/only-remote.txt"), "r");
    { let o = w.run_one(); assert!(o.ok, "{o:?}\n{}", w.log_text()); }
    assert!(!w.remote("Docs/only-local.txt").exists());
    assert_eq!(World::read(w.local("Docs/only-remote.txt")), "r");
    World::tick();

    // upload-only: Drive changes stay on Drive
    w.config.pairs[0].direction = Direction::UploadOnly;
    World::put(w.local("Docs/up.txt"), "u");
    World::put(w.remote("Docs/down.txt"), "d");
    let downloads = w.calls().matches("filesystem download").count();
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/up.txt")), "u");
    assert!(!w.local("Docs/down.txt").exists());
    assert_eq!(w.calls().matches("filesystem download").count(), downloads);
}

#[test]
fn a_failed_upload_is_retried_next_run() {
    let w = World::new("upfail");
    World::put(w.remote("Docs/a.txt"), "a");
    { let o = w.run_one(); assert!(o.ok, "{o:?}\n{}", w.log_text()); }
    World::tick();
    World::put(w.local("Docs/new.txt"), "n");
    w.ctl("fail-upload", "Docs\n");
    let outcome = w.run_one();
    assert!(!outcome.ok);
    assert!(outcome.errors[0].contains("upload Docs"), "{:?}", outcome.errors);
    assert_eq!(w.status(), "failed");
    w.ctl("fail-upload", "");
    World::tick();
    { let o = w.run_one(); assert!(o.ok, "{o:?}\n{}", w.log_text()); }
    assert_eq!(World::read(w.remote("Docs/new.txt")), "n", "the stamp did not move, so the file was picked up again");
}

#[test]
fn pause_lock_and_second_pair() {
    let mut w = World::new("multi");
    World::put(w.remote("Work/w.txt"), "w");
    World::put(w.remote("Docs/a.txt"), "a");
    fs::create_dir_all(w.root.join("work")).unwrap();
    w.config.pairs[0].remote = "/my-files/Docs".into();
    w.config.pairs.push(Pair {
        id: "work".into(),
        local: w.root.join("work").display().to_string(),
        remote: "/my-files/Work".into(),
        ..Pair::default()
    });

    w.config.paused = true;
    assert!(matches!(w.run(), RunResult::Paused));
    assert!(w.calls().is_empty());
    w.config.paused = false;

    {
        let _held = RunLock::acquire(&w.state()).unwrap().expect("lock is free");
        assert!(engine::is_running(&w.state()));
        assert!(matches!(w.run(), RunResult::Busy));
    }
    assert!(!engine::is_running(&w.state()));

    let RunResult::Done(outcomes) = w.run() else { panic!() };
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.iter().all(|o| o.ok), "{}", w.log_text());
    assert_eq!(World::read(w.local("a.txt")), "a");
    assert_eq!(World::read(w.root.join("work/w.txt")), "w");
    assert_eq!(World::read(w.state().join("pairs/work/status")).trim(), "synced");
    assert_eq!(w.status(), "synced");

    // overlapping pairs are refused before anything runs
    w.config.pairs[1].local = w.local("inside").display().to_string();
    let RunResult::Done(outcomes) = w.run() else { panic!() };
    assert!(outcomes.iter().all(|o| !o.ok));
    assert!(outcomes[0].errors[0].contains("overlap"));
}

#[test]
fn mark_result_only_touches_runs_left_as_syncing() {
    let w = World::new("mark");
    World::put(w.remote("a.txt"), "a");
    { let o = w.run_one(); assert!(o.ok, "{o:?}\n{}", w.log_text()); }
    engine::mark_result(&w.config, &w.state(), false, false);
    assert_eq!(w.status(), "synced", "a finished run keeps its result");
    fs::write(w.state().join("status"), "syncing\n").unwrap();
    engine::mark_result(&w.config, &w.state(), false, false);
    assert_eq!(w.status(), "failed", "a killed run is marked as failed");
}

#[test]
fn stopping_marks_folders_paused_until_the_next_run() {
    let mut w = World::new("stop");
    World::put(w.remote("a.txt"), "a");
    { let o = w.run_one(); assert!(o.ok, "{o:?}\n{}", w.log_text()); }
    w.config.paused = true;
    assert!(engine::stop_runs(&w.config, &w.state(), false, std::time::Duration::from_secs(1), false));
    assert_eq!(w.status(), "paused");
    assert!(matches!(w.run(), RunResult::Paused));
    assert_eq!(w.status(), "paused", "the timer leaves a stopped folder stopped");
    {
        let _held = RunLock::acquire(&w.state()).unwrap().expect("lock is free");
        assert!(!engine::mark_paused(&w.config, &w.state(), false), "never under a running sync");
    }
    w.config.paused = false;
    let RunResult::Done(outcomes) = w.run() else { panic!() };
    assert!(outcomes.iter().all(|o| o.ok), "{}", w.log_text());
    assert_eq!(w.status(), "synced", "Start syncs again");
    engine::mark_result(&w.config, &w.state(), false, false);
    fs::write(w.state().join("status"), "paused\n").unwrap();
    engine::mark_result(&w.config, &w.state(), false, false);
    assert_eq!(w.status(), "paused", "a killed run's clean-up leaves a stopped folder stopped");
}

#[test]
fn a_stopped_run_is_not_a_failure() {
    let w = World::new("stopped");
    World::put(w.remote("Docs/a.txt"), "a");
    w.ctl("slow", "30");
    let cancel = Cancel::new();
    let started = std::time::Instant::now();
    let result = std::thread::scope(|s| {
        let stopper = cancel.clone();
        s.spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(1));
            stopper.cancel();
        });
        let log = |msg: &str| w.log.lock().unwrap().push(msg.to_string());
        engine::run(&w.config, &w.state(), None, false, false, &cancel, &log)
    });
    assert!(started.elapsed() < std::time::Duration::from_secs(20), "the transfer was stopped at once");
    assert!(result.stopped() && !result.success());
    let RunResult::Done(outcomes) = result else { panic!() };
    assert!(outcomes[0].stopped && outcomes[0].errors.is_empty(), "{:?}", outcomes[0]);
    assert!(w.log_text().contains("stopped before it finished"), "{}", w.log_text());
    assert_eq!(w.status(), "syncing", "not failed: the next sync goes on");
    let last = history::load(&w.state()).pop().unwrap();
    assert!(last.stopped && !last.ok && last.errors.is_empty(), "{last:?}");
    assert_eq!(last.summary(), "Stopped before it finished");

    fs::remove_file(w.root.join("ctl/slow")).unwrap();
    { let o = w.run_one(); assert!(o.ok && !o.stopped, "{o:?}\n{}", w.log_text()); }
    assert_eq!(World::read(w.local("Docs/a.txt")), "a");
    assert_eq!(w.status(), "synced");
}

#[test]
fn folders_already_on_drive_are_green_while_the_rest_downloads() {
    // never synced, and the local folder already holds most of Drive (an
    // earlier run downloaded it): what matches Drive shows as synced at once,
    // not only after every download is done
    let w = World::new("early");
    for (rel, text) in [
        ("Photos/2023/x.jpg", "x"),
        ("Photos/2024/a.jpg", "aa"),
        ("Photos/2024/deep/c.jpg", "ccc"),
        ("top.txt", "top"),
    ] {
        World::put(w.remote(rel), text);
        World::put(w.local(rel), text);
    }
    World::put(w.remote("Later/l.txt"), "on Drive only");
    World::put(w.local("Photos/2024/mine.jpg"), "only here");
    World::put(w.local("Other/o.txt"), "only here");
    World::tick();

    w.ctl("slow", "30");
    let cancel = Cancel::new();
    let states = std::thread::scope(|s| {
        let stopper = cancel.clone();
        let w = &w;
        let watcher = s.spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !w.calls().contains("filesystem download") && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            // while the first download is still going on
            let roots = pds_core::status::read_roots(&w.state());
            let now = pds_core::util::now_secs();
            let states: Vec<(&str, Option<pds_core::status::State>)> = [
                "Photos/2023",
                "Photos/2023/x.jpg",
                "Photos/2024/a.jpg",
                "Photos/2024/deep",
                "Photos/2024/mine.jpg",
                "Photos/2024",
                "Photos",
                "top.txt",
                "Other",
            ]
            .into_iter()
            .map(|rel| (rel, roots.first().and_then(|r| pds_core::status::path_state(&r.path, &w.local(rel), &r.params, now))))
            .collect();
            stopper.cancel();
            states
        });
        let log = |msg: &str| w.log.lock().unwrap().push(msg.to_string());
        let result = engine::run(&w.config, &w.state(), None, false, false, &cancel, &log);
        assert!(result.stopped(), "{result:?}\n{}", w.log_text());
        watcher.join().unwrap()
    });
    use pds_core::status::State::{Synced, Syncing};
    let expected = [
        ("Photos/2023", Some(Synced)),
        ("Photos/2023/x.jpg", Some(Synced)),
        ("Photos/2024/a.jpg", Some(Synced)),
        ("Photos/2024/deep", Some(Synced)),
        ("Photos/2024/mine.jpg", Some(Syncing)),
        ("Photos/2024", Some(Syncing)),
        ("Photos", Some(Syncing)),
        ("top.txt", Some(Synced)),
        ("Other", Some(Syncing)),
    ];
    assert_eq!(states, expected, "{}", w.log_text());
    assert!(w.log_text().contains("compared 5 local folder(s) with Drive: 4 file(s) already there, 1 not yet or different"), "{}", w.log_text());

    // the next run goes on: nothing is compared twice, only what is new goes up
    fs::remove_file(w.root.join("ctl/slow")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert_eq!(uploaded_files(&w), ["Other/o.txt", "Photos/2024/mine.jpg"]);
    assert_eq!(World::read(w.local("Later/l.txt")), "on Drive only");
    assert_eq!(w.log_text().matches("local folder(s) with Drive").count(), 1, "compared once: {}", w.log_text());
    assert!(w.log_text().contains("Photos: 3 file(s) already on Drive, 1 file(s) and 0 empty folder(s) to upload"), "{}", w.log_text());
    assert_eq!(w.status(), "synced");
}

#[test]
fn a_new_pair_creates_its_drive_folder() {
    let mut w = World::new("mkdir");
    World::put(w.local("notes.txt"), "n");
    w.config.pairs[0].remote = "/my-files/New Folder".into();
    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert!(w.log_text().contains("creating the Drive folder /my-files/New Folder"));
    assert_eq!(World::read(w.remote("New Folder/notes.txt")), "n");

    // the parent must exist: nothing is created recursively by guessing
    w.config.pairs[0].remote = "/my-files/Missing/Deeper".into();
    let outcome = w.run_one();
    assert!(!outcome.ok);
    assert!(!w.remote("Missing").exists());
}

#[test]
fn a_repointed_pair_starts_fresh() {
    let mut w = World::new("moved");
    World::put(w.remote("A/a.txt"), "a");
    fs::create_dir_all(w.remote("B")).unwrap();
    w.config.pairs[0].remote = "/my-files/A".into();
    { let o = w.run_one(); assert!(o.ok, "{o:?}\n{}", w.log_text()); }
    World::tick();

    // same local folder, other Drive folder: everything local has to go up
    w.config.pairs[0].remote = "/my-files/B".into();
    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert!(w.log_text().contains("treating it as a new one"));
    assert_eq!(World::read(w.remote("B/a.txt")), "a");

    engine::forget_pair_state(&w.state(), "default");
    assert!(!w.state().join("status").exists() && !w.state().join("root").exists());
    assert!(w.state().join("history.json").exists());
}

#[test]
fn sign_in_reports_the_address_and_waits() {
    let w = World::new("login");
    w.ctl("not-logged-in", "");
    let cli = pds_core::cli::Cli::find(&w.config.cli_path).unwrap();
    assert_eq!(cli.list("/my-files"), Err(pds_core::cli::CliError::NotLoggedIn));

    // cancelled while waiting for the browser
    let cancel = Cancel::new();
    let mut seen = Vec::new();
    let result = cli.login(&cancel, &mut |url| {
        seen.push(url.to_string());
        cancel.cancel();
    });
    assert_eq!(result, Err(pds_core::cli::CliError::Cancelled));
    assert_eq!(seen, ["https://account.proton.me/fake-sign-in#selector"]);

    // finished in the browser
    w.ctl("login-done", "");
    assert_eq!(cli.login(&Cancel::new(), &mut |_| {}), Ok(true));
    assert!(cli.list("/my-files").is_ok());
}

/// Counts the CLI calls that start with `command` and mention `item`.
fn count_calls(w: &World, command: &str, item: &str) -> usize {
    w.calls().lines().filter(|l| l.starts_with(command) && l.split(' ').any(|a| a.ends_with(&format!("/{item}")))).count()
}

#[test]
fn an_unfinished_round_goes_on_where_it_stopped() {
    // never synced, but the local folder already has files (like a folder
    // that an older setup filled): the first round is long and may break off
    let w = World::new("round");
    World::put(w.remote("Good/a.txt"), "aaaa");
    World::put(w.remote("Bad/b.txt"), "bbbbbbbb");
    World::put(w.local("Mine/m.txt"), "mine");
    World::put(w.local("Other/o.txt"), "other");
    let round = || engine::Round::load(&w.state());

    // 1: Bad breaks off; Good is done, nothing is uploaded
    w.ctl("fail-download", "Bad\n");
    assert!(!w.run_one().ok);
    assert!(round().is_some_and(|r| r.downloaded.contains_key("Good") && !r.downloaded.contains_key("Bad")), "{:?}", round());
    assert_eq!(w.calls().matches("filesystem upload").count(), 0);

    // 2: Good is not fetched again, Bad is; Mine goes up, Other fails
    w.ctl("fail-download", "");
    w.ctl("fail-upload", "Other\n");
    World::tick();
    let outcome = w.run_one();
    assert!(!outcome.ok);
    assert!(w.log_text().contains("going on with this sync round: 1 of 2"), "{}", w.log_text());
    assert_eq!(count_calls(&w, "filesystem download", "Good"), 1, "{}", w.calls());
    assert_eq!(count_calls(&w, "filesystem download", "Bad"), 2);
    assert_eq!(World::read(w.local("Bad/b.txt")), "bbbbbbbb");
    assert_eq!(World::read(w.remote("Mine/m.txt")), "mine");
    assert_eq!(count_calls(&w, "filesystem upload", "Good"), 0, "what came from Drive is not sent back: {}", w.calls());
    assert_eq!(count_calls(&w, "filesystem upload", "Bad"), 0, "{}", w.calls());
    assert!(round().is_some_and(|r| r.uploaded.contains_key("Mine") && !r.uploaded.contains_key("Other")));
    assert!(!w.state().join("synced-until").exists());

    // 3: only Other is left to do; the round ends and the folder is green
    w.ctl("fail-upload", "");
    World::tick();
    World::put(w.local("Mine/later.txt"), "changed during the round");
    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert_eq!(World::read(w.remote("Other/o.txt")), "other");
    assert_eq!(World::read(w.remote("Mine/later.txt")), "changed during the round");
    assert_eq!(count_calls(&w, "filesystem download", "Good"), 1, "{}", w.calls());
    assert_eq!(count_calls(&w, "filesystem download", "Bad"), 2, "{}", w.calls());
    assert_eq!(count_calls(&w, "filesystem upload", "Good") + count_calls(&w, "filesystem upload", "Bad"), 0);
    assert_eq!(w.status(), "synced");
    assert!(w.state().join("synced-until").exists() && w.state().join("last-success").exists());
    assert!(round().is_none(), "a finished round is forgotten");

    // 4: a new round: what did not change on Drive is not walked through
    // again, and nothing is sent twice
    World::tick();
    let uploads = w.calls().matches("filesystem upload").count();
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(count_calls(&w, "filesystem download", "Good"), 1, "{}", w.calls());
    assert_eq!(count_calls(&w, "filesystem download", "Bad"), 2, "{}", w.calls());
    assert_eq!(w.calls().matches("filesystem upload").count(), uploads);
    assert!(round().is_none());
}

#[test]
fn an_interrupted_first_run_stays_a_first_run() {
    let w = World::new("firstround");
    World::put(w.remote("A/a.txt"), "a");
    World::put(w.remote("B/b.txt"), "b");
    w.ctl("fail-download", "B\n");
    assert!(!w.run_one().ok);
    assert!(engine::Round::load(&w.state()).is_some_and(|r| r.first_run));
    w.ctl("fail-download", "");
    World::tick();
    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert!(w.log_text().contains("first run"), "{}", w.log_text());
    assert_eq!(w.calls().matches("filesystem upload").count(), 0, "{}", w.calls());
    assert_eq!(count_calls(&w, "filesystem download", "A"), 1);
    assert_eq!(w.status(), "synced");
}

fn uploaded_files(w: &World) -> Vec<String> {
    let text = fs::read_to_string(w.root.join("ctl/uploaded")).unwrap_or_default();
    let mut files: Vec<String> = text.lines().map(str::to_string).collect();
    files.sort();
    files
}

#[test]
fn a_folder_filled_before_the_first_sync_is_compared_with_drive() {
    // never synced, and the local folder already holds copies of Drive (an
    // older setup filled it): only what is missing or different goes up
    let w = World::new("adopt");
    for (rel, text) in [
        ("Docs/same.txt", "same"),
        ("Docs/deep/same2.txt", "same2"),
        ("Docs/old.txt", "uploaded in 2024"),
        ("Docs/edited.txt", "v1"),
        ("Docs/bigger.txt", "a"),
        ("Photos/p.jpg", "jpeg"),
        ("top.txt", "top"),
    ] {
        World::put(w.remote(rel), text);
        World::put(w.local(rel), text);
    }
    w.ctl("no-sha1", "old.txt\n");
    World::put(w.local("Docs/edited.txt"), "v2"); // same size, other content
    World::put(w.local("Docs/bigger.txt"), "abc");
    World::put(w.local("Docs/new.txt"), "new");
    World::put(w.local("Docs/deep/new2.txt"), "new2");
    World::put(w.local("New/n.txt"), "n");
    World::put(w.local("New/inner/m.txt"), "m");
    fs::create_dir_all(w.local("Docs/empty")).unwrap();
    fs::create_dir_all(w.remote("Photos/already")).unwrap();
    fs::create_dir_all(w.local("Photos/already")).unwrap();

    // files changed in the second of a check count as changed after it
    World::tick();

    // New breaks off: Docs and Photos are done and green, New is not
    w.ctl("fail-upload", "New\n");
    let outcome = w.run_one();
    assert!(!outcome.ok, "{}", w.log_text());
    assert!(w.log_text().contains("comparing with Drive first"), "{}", w.log_text());
    assert!(w.log_text().contains("Docs: 3 file(s) already on Drive, 4 file(s) and 1 empty folder(s) to upload"), "{}", w.log_text());
    assert_eq!(uploaded_files(&w), ["Docs/bigger.txt", "Docs/deep/new2.txt", "Docs/edited.txt", "Docs/new.txt"]);
    assert_eq!(World::read(w.remote("Docs/edited.txt")), "v2");
    assert_eq!(World::read(w.remote("Docs/bigger.txt")), "abc");
    assert!(w.remote("Docs/empty").is_dir());
    assert_eq!(count_calls(&w, "filesystem upload", "Photos"), 0, "{}", w.calls());
    assert_eq!(count_calls(&w, "filesystem upload", "top.txt"), 0, "{}", w.calls());
    assert_eq!(outcome.uploaded, 4);
    // the Drive folder New is missing, so nothing below it is listed
    assert!(!w.calls().contains("list /my-files/New"), "{}", w.calls());

    let roots = pds_core::status::read_roots(&w.state());
    assert_eq!(roots.len(), 1);
    let (root, params) = (&roots[0].path, &roots[0].params);
    let round = params.round.as_ref().expect("the round's progress is written");
    for name in ["Docs", "Photos", "top.txt"] {
        assert!(round.contains_key(std::ffi::OsStr::new(name)), "{name}: {round:?}");
    }
    assert!(!round.contains_key(std::ffi::OsStr::new("New")));
    assert!(params.synced_until.is_none());
    use pds_core::status::{path_state, State};
    let now = pds_core::util::now_secs();
    assert_eq!(path_state(root, &w.local("Docs/deep"), params, now), Some(State::Synced));
    assert_eq!(path_state(root, &w.local("Photos"), params, now), Some(State::Synced));
    assert_eq!(path_state(root, &w.local("New"), params, now), Some(State::Failed));
    assert_eq!(path_state(root, &w.local("New/inner/m.txt"), params, now), Some(State::Failed));

    // the next run sends only New; then the first sync is complete
    w.ctl("fail-upload", "");
    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert_eq!(World::read(w.remote("New/inner/m.txt")), "m");
    assert_eq!(count_calls(&w, "filesystem upload", "Docs"), 1, "{}", w.calls());
    assert!(!w.state().join("round-progress").exists());
    assert!(w.state().join("synced-until").exists());
    let roots = pds_core::status::read_roots(&w.state());
    let now = pds_core::util::now_secs();
    assert_eq!(path_state(&roots[0].path, &w.local("New"), &roots[0].params, now), Some(State::Synced));

    // and nothing is sent again after that
    World::tick();
    let uploads = w.calls().matches("filesystem upload").count();
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(w.calls().matches("filesystem upload").count(), uploads);
}

/// How many CLI calls were made so far.
fn mark(w: &World) -> usize {
    w.calls().lines().count()
}

/// The CLI calls made after `mark`.
fn calls_since(w: &World, mark: usize) -> String {
    w.calls().lines().skip(mark).collect::<Vec<_>>().join("\n")
}

fn walked(calls: &str, item: &str) -> bool {
    calls.lines().any(|l| l.starts_with("filesystem download") && l.contains(&format!(" /my-files/{item} ")))
}

/// Waits (up to 20 s) until a CLI call containing `what` was made after `mark`.
fn wait_for_call(w: &World, mark: usize, what: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !calls_since(w, mark).contains(what) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn drive_folders_that_did_not_change_are_not_walked_through_again() {
    let mut w = World::new("seen");
    // (the passes that sync a pair where deletions, renames and moves are not synced)
    w.config.sync_moves_and_deletions = false;
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/deep/b.txt"), "beta");
    World::put(w.remote("Photos/p.jpg"), "jpeg");
    World::put(w.remote("top.txt"), "top");
    assert!(w.run_one().ok, "{}", w.log_text());
    assert!(walked(&w.calls(), "Docs") && walked(&w.calls(), "Photos") && walked(&w.calls(), "top.txt"), "{}", w.calls());

    // 1: nothing changed anywhere: one question to Drive, and no walk
    World::tick();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(calls_since(&w, at), "filesystem size /my-files -j", "{}", w.log_text());
    assert!(w.log_text().contains("nothing new on Drive since the last sync"), "{}", w.log_text());

    // 2: something new on Drive in one folder: only that one is walked through
    World::put(w.remote("Docs/deep/new.txt"), "new on Drive");
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    let calls = calls_since(&w, at);
    assert_eq!(World::read(w.local("Docs/deep/new.txt")), "new on Drive");
    assert!(walked(&calls, "Docs") && !walked(&calls, "Photos") && !walked(&calls, "top.txt"), "{calls}");
    assert!(w.log_text().contains("2 of 3 item(s) on Drive hold nothing new and are skipped"), "{}", w.log_text());

    // 3: a local file that is on Drive is deleted: Drive brings it back, as before
    World::tick();
    fs::remove_file(w.local("Photos/p.jpg")).unwrap();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    let calls = calls_since(&w, at);
    assert_eq!(World::read(w.local("Photos/p.jpg")), "jpeg");
    assert!(walked(&calls, "Photos") && !walked(&calls, "Docs"), "{calls}");
    // ... also what the last walk fetched, and a file at the top
    fs::remove_file(w.local("Docs/deep/new.txt")).unwrap();
    fs::remove_file(w.local("top.txt")).unwrap();
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(World::read(w.local("Docs/deep/new.txt")), "new on Drive");
    assert_eq!(World::read(w.local("top.txt")), "top");

    // 4: a rename on Drive changes no totals; the walk that is due after a day finds it
    fs::rename(w.remote("Docs/a.txt"), w.remote("Docs/renamed.txt")).unwrap();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(calls_since(&w, at), "filesystem size /my-files -j");
    assert!(!w.local("Docs/renamed.txt").exists());
    let file = w.state().join("drive-seen.json");
    let mut seen: serde_json::Value = serde_json::from_str(&World::read(file.clone())).unwrap();
    for (_, item) in seen["items"].as_object_mut().unwrap() {
        item["walked"] = (item["walked"].as_i64().unwrap() - engine::FULL_WALK_SECS - 60).into();
    }
    fs::write(&file, seen.to_string()).unwrap();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    let calls = calls_since(&w, at);
    assert!(walked(&calls, "Docs") && walked(&calls, "Photos"), "{calls}");
    assert_eq!(World::read(w.local("Docs/renamed.txt")), "alpha");

    // 5: with other exclude patterns, what was learned is void
    assert!(w.run_one().ok);
    w.config.pairs[0].exclude = vec!["*.bak".to_string()];
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    let calls = calls_since(&w, at);
    assert!(walked(&calls, "Docs") && walked(&calls, "Photos"), "{calls}");
}

#[test]
fn after_an_upload_the_folder_is_not_walked_through_again() {
    let mut w = World::new("sent");
    // (the passes that sync a pair where deletions, renames and moves are not synced)
    w.config.sync_moves_and_deletions = false;
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Other/o.txt"), "o");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    // a new file in a new folder and a changed file go up
    World::put(w.local("Docs/new/n.txt"), "new");
    World::put(w.local("Docs/a.txt"), "alpha, edited");
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.uploaded == 2, "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/new/n.txt")), "new");
    assert!(!calls_since(&w, at).contains("filesystem download"), "{}", calls_since(&w, at));

    // before sending, Drive was asked whether the new folder is there (only
    // that: the changed file is known to be, and what is in a new folder is new)
    let calls = calls_since(&w, at);
    let lists: Vec<&str> = calls.lines().filter(|l| l.starts_with("filesystem list")).collect();
    assert_eq!(lists, ["filesystem list /my-files/Docs -j"], "{calls}");
    assert!(!w.log_text().contains("looks through it on Drive"), "{}", w.log_text());

    // Drive's totals changed by exactly what went up: the next run asks
    // folder by folder and walks through none of them
    World::tick();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    let calls = calls_since(&w, at);
    assert!(calls.contains("filesystem size /my-files/Docs -j") && !calls.contains("filesystem download"), "{calls}");
    // ... and the one after that asks once
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(calls_since(&w, at), "filesystem size /my-files -j");
}

#[test]
fn what_someone_else_adds_during_an_upload_is_not_missed() {
    let mut w = World::new("race");
    // (the passes that sync a pair where deletions, renames and moves are not synced)
    w.config.sync_moves_and_deletions = false;
    World::put(w.remote("Docs/a.txt"), "alpha");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    // while this run uploads a new file, another device adds one to the same folder
    World::put(w.local("Docs/mine.txt"), "mine");
    w.ctl("slow", "2");
    let at = mark(&w);
    std::thread::scope(|s| {
        let w = &w;
        s.spawn(move || {
            wait_for_call(w, at, "filesystem upload");
            World::put(w.remote("Docs/theirs.txt"), "theirs");
        });
        assert!(w.run_one().ok, "{}", w.log_text());
    });
    fs::remove_file(w.root.join("ctl/slow")).unwrap();
    assert_eq!(World::read(w.remote("Docs/mine.txt")), "mine");
    assert!(!w.local("Docs/theirs.txt").exists());

    // Drive counts more new items than this run sent: the folder is walked through next time
    World::tick();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert!(walked(&calls_since(&w, at), "Docs"), "{}", calls_since(&w, at));
    assert_eq!(World::read(w.local("Docs/theirs.txt")), "theirs");
}

#[test]
fn a_picture_without_a_preview_does_not_fail_the_upload() {
    let w = World::new("preview");
    World::put(w.remote("Docs/a.txt"), "alpha");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    World::put(w.local("Docs/scan.tiff"), "tiff data");
    World::put(w.local("Docs/photo.jpg"), "jpeg data");
    w.ctl("no-preview", "scan.tiff\n");
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/scan.tiff")), "tiff data");
    assert_eq!(World::read(w.remote("Docs/photo.jpg")), "jpeg data");
    assert!(w.log_text().contains("no preview picture could be made"), "{}", w.log_text());
    let calls = calls_since(&w, at);
    let uploads: Vec<&str> = calls.lines().filter(|l| l.starts_with("filesystem upload")).collect();
    assert_eq!(uploads.len(), 2, "{calls}");
    assert!(!uploads[0].contains(" -t ") && uploads[1].contains(" merge -t "), "{calls}");
    assert_eq!(w.status(), "synced");
}

#[test]
fn a_file_edited_during_a_broken_download_stays_where_it_is() {
    let mut w = World::new("edited");
    // (the passes that sync a pair where deletions, renames and moves are not synced)
    w.config.sync_moves_and_deletions = false;
    World::put(w.remote("Docs/report.txt"), "as on Drive");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    // Drive has a new file; fetching it breaks off half-way, and meanwhile
    // the person edits a file that is on Drive
    World::put(w.remote("Docs/big.bin"), "0123456789");
    w.ctl("fail-download", "Docs\n");
    w.ctl("slow", "2");
    let at = mark(&w);
    std::thread::scope(|s| {
        let w = &w;
        s.spawn(move || {
            wait_for_call(w, at, "filesystem download");
            World::put(w.local("Docs/report.txt"), "edited meanwhile");
        });
        assert!(!w.run_one().ok);
    });
    assert_eq!(World::read(w.local("Docs/report.txt")), "edited meanwhile", "an edit is not a broken download: {}", w.log_text());
    assert!(!w.local("Docs/big.bin").exists(), "the half-written file is set aside: {}", w.log_text());
    assert!(!w.state().join("download-before").exists());

    // the next run fetches the file and sends the edit
    w.ctl("fail-download", "");
    fs::remove_file(w.root.join("ctl/slow")).unwrap();
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(World::read(w.local("Docs/big.bin")), "0123456789");
    assert_eq!(World::read(w.remote("Docs/report.txt")), "edited meanwhile");
}

#[test]
fn an_old_marker_does_not_take_later_edits_for_broken_downloads() {
    let w = World::new("oldmarker");
    World::put(w.remote("Docs/report.txt"), "as on Drive");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    // a download was stopped an hour ago (by a version that kept no list of
    // what was there before it), and the file was edited since
    let marker = w.state().join("download-in-progress");
    fs::write(&marker, "").unwrap();
    pds_core::util::touch_at(&marker, pds_core::util::now_secs() - 3600).unwrap();
    World::put(w.local("Docs/report.txt"), "edited since");

    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    assert_eq!(World::read(w.local("Docs/report.txt")), "edited since", "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/report.txt")), "edited since");
    assert!(!w.log_text().contains("setting aside"), "{}", w.log_text());
    assert!(!marker.exists());
}

/// A folder tree that is on Drive already, except for three files.
fn fill_tree(w: &World) {
    for a in 0..6 {
        for b in 0..5 {
            let rel = format!("Tree/a{a}/b{b}/f.txt");
            World::put(w.remote(&rel), &rel);
            World::put(w.local(&rel), &rel);
        }
    }
    World::put(w.local("Tree/a0/b0/only-here.txt"), "x");
    World::put(w.remote("Tree/a1/b1/changed.txt"), "as on Drive");
    World::put(w.local("Tree/a1/b1/changed.txt"), "other here");
    World::put(w.local("Tree/gone/deep/er/x.txt"), "x");
    World::tick();
}

fn check_tree(w: &World) {
    let outcome = w.run_one();
    assert!(outcome.ok, "{}", w.log_text());
    // the synced folder, Tree, six folders and thirty below them; not `gone`
    assert!(w.log_text().contains("compared 38 local folder(s) with Drive: 30 file(s) already there, 2 not yet or different"), "{}", w.log_text());
    assert_eq!(uploaded_files(w), ["Tree/a0/b0/only-here.txt", "Tree/a1/b1/changed.txt", "Tree/gone/deep/er/x.txt"]);
    assert_eq!(World::read(w.remote("Tree/a1/b1/changed.txt")), "other here");
    assert!(!w.calls().contains("/my-files/Tree/gone"), "nothing below a folder that is not on Drive is listed: {}", w.calls());
    assert_eq!(w.status(), "synced");
}

#[test]
fn many_folders_are_compared_several_at_a_time() {
    let w = World::new("many");
    fill_tree(&w);
    check_tree(&w);
    // every folder below the top is reached by its id, once
    let by_id = w.calls().lines().filter(|l| l.starts_with("filesystem list /my-files/uid~")).count();
    assert_eq!(by_id, 37, "{}", w.calls());
}

#[test]
fn folders_are_compared_by_path_where_ids_do_not_work() {
    let mut w = World::new("nouid");
    w.config.parallel_checks = 1;
    w.ctl("no-uid-paths", "");
    fill_tree(&w);
    check_tree(&w);
    assert!(w.calls().contains("filesystem list /my-files/Tree/a5/b4 -j"), "{}", w.calls());
    // one folder is finished, with everything below it, before the next one is begun
    let calls = w.calls();
    let at = |rel: &str| calls.find(&format!("filesystem list /my-files/{rel} -j")).unwrap_or_else(|| panic!("{rel} was not listed: {calls}"));
    assert!(at("Tree") < at("Tree/a0") && at("Tree/a0") < at("Tree/a0/b0") && at("Tree/a0/b4") < at("Tree/a1"), "{calls}");
    assert!(at("Tree/a1/b4") < at("Tree/a2") && at("Tree/a4/b4") < at("Tree/a5"), "{calls}");
}

#[test]
fn a_folder_looked_through_and_sent_to_in_one_run_stays_in_step() {
    let mut w = World::new("both");
    // (the passes that sync a pair where deletions, renames and moves are not synced)
    w.config.sync_moves_and_deletions = false;
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/sub/b.txt"), "beta");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    // Drive has something new and so has the local folder, in the same run
    World::put(w.remote("Docs/sub/theirs.txt"), "theirs");
    World::put(w.local("Docs/sub/mine.txt"), "mine");
    World::put(w.local("Docs/a.txt"), "alpha, edited");
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    let calls = calls_since(&w, at);
    assert!(walked(&calls, "Docs"), "{calls}");
    assert_eq!(World::read(w.local("Docs/sub/theirs.txt")), "theirs");
    assert_eq!(World::read(w.remote("Docs/sub/mine.txt")), "mine");
    assert_eq!(World::read(w.remote("Docs/a.txt")), "alpha, edited");
    // only the folder with files that may be new was listed: once for what
    // the download brought, once for what the upload adds
    assert_eq!(calls.matches("filesystem list /my-files/Docs/sub -j").count(), 2, "{calls}");
    assert!(!calls.contains("filesystem list /my-files/Docs -j"), "{calls}");
    assert!(!w.log_text().contains("looks through it on Drive"), "{}", w.log_text());

    World::tick();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert!(!calls_since(&w, at).contains("filesystem download"), "{}", calls_since(&w, at));
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(calls_since(&w, at), "filesystem size /my-files -j");
}

#[test]
fn a_sent_file_that_is_on_drive_already_is_not_counted_as_new() {
    let mut w = World::new("fresh");
    // (the passes that sync a pair where deletions, renames and moves are not synced)
    w.config.sync_moves_and_deletions = false;
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/sub/b.txt"), "beta");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    // nothing is known about what is on Drive (as after `sync --full`), a
    // file that is there was edited, and one is new
    fs::remove_file(w.state().join("drive-seen.json")).unwrap();
    World::put(w.local("Docs/a.txt"), "alpha, edited");
    World::put(w.local("Docs/sub/new.txt"), "new");
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.uploaded == 2, "{}", w.log_text());
    let calls = calls_since(&w, at);
    assert!(walked(&calls, "Docs"), "{calls}");
    // Drive was asked about each of them, level by level
    assert_eq!(calls.matches("filesystem list /my-files/Docs -j").count(), 1, "{calls}");
    assert_eq!(calls.matches("filesystem list /my-files/Docs/sub -j").count(), 1, "{calls}");
    assert!(!w.log_text().contains("looks through it on Drive"), "{}", w.log_text());

    // one item was added, as counted: the folder is in step
    World::tick();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert!(!calls_since(&w, at).contains("filesystem download"), "{}", calls_since(&w, at));
}

#[test]
fn an_upload_into_very_many_folders_is_checked_by_looking_through_drive() {
    let mut w = World::new("manynew");
    // (the passes that sync a pair where deletions, renames and moves are not synced)
    w.config.sync_moves_and_deletions = false;
    for i in 0..66 {
        World::put(w.remote(&format!("Many/d{i}/f.txt")), "f");
    }
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    for i in 0..66 {
        World::put(w.local(&format!("Many/d{i}/new.txt")), "new");
    }
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.uploaded == 66, "{}", w.log_text());
    // too many folders to ask Drive about one by one
    assert!(!calls_since(&w, at).contains("filesystem list /my-files/Many"), "{}", calls_since(&w, at));
    assert!(w.log_text().contains("Many: what the upload added could not be told; the next sync looks through it on Drive"), "{}", w.log_text());

    World::tick();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert!(walked(&calls_since(&w, at), "Many"), "{}", calls_since(&w, at));
    // ... and after that it is in step again
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(calls_since(&w, at), "filesystem size /my-files -j");
}

#[test]
fn a_download_only_folder_fetches_what_was_removed_locally() {
    let mut w = World::new("downonly");
    w.config.pairs[0].direction = Direction::DownloadOnly;
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.local("Docs/mine.txt"), "mine");
    assert!(w.run_one().ok, "{}", w.log_text());
    assert!(!w.remote("Docs/mine.txt").exists());
    World::tick();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(calls_since(&w, at), "filesystem size /my-files -j");

    fs::remove_file(w.local("Docs/a.txt")).unwrap();
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(World::read(w.local("Docs/a.txt")), "alpha");
    assert!(!w.calls().contains("filesystem upload"), "{}", w.calls());
}

#[test]
fn what_is_edited_while_drive_is_looked_through_still_goes_up() {
    let mut w = World::new("during");
    // (the passes that sync a pair where deletions, renames and moves are not synced)
    w.config.sync_moves_and_deletions = false;
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/sub/b.txt"), "beta");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    // Drive has a new file, so the folder is looked through; meanwhile the
    // person edits a file in it, saves a new one and makes a folder
    World::put(w.remote("Docs/sub/theirs.txt"), "theirs");
    w.ctl("slow", "2");
    let at = mark(&w);
    std::thread::scope(|s| {
        let w = &w;
        s.spawn(move || {
            wait_for_call(w, at, "filesystem download");
            World::put(w.local("Docs/a.txt"), "alpha, edited meanwhile");
            World::put(w.local("Docs/sub/mine.txt"), "mine");
            fs::create_dir_all(w.local("Docs/made-here")).unwrap();
        });
        assert!(w.run_one().ok, "{}", w.log_text());
    });
    fs::remove_file(w.root.join("ctl/slow")).unwrap();
    assert_eq!(World::read(w.local("Docs/sub/theirs.txt")), "theirs");
    // what the person did is on Drive after that same sync ...
    assert_eq!(World::read(w.remote("Docs/a.txt")), "alpha, edited meanwhile", "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/sub/mine.txt")), "mine", "{}", w.log_text());
    assert!(w.remote("Docs/made-here").is_dir(), "{}", w.log_text());
    assert!(w.log_text().contains("Docs: 2 new item(s) here did not come from Drive"), "{}", w.log_text());
    // ... and what came from Drive is not sent back
    let sent = uploaded_files(&w);
    assert!(!sent.iter().any(|f| f.ends_with("theirs.txt") || f.ends_with("b.txt")), "{sent:?}");

    // the next sync has nothing to do: nothing is sent twice, and the folder
    // is in step with Drive (what was sent there is accounted for)
    World::tick();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(uploaded_files(&w), sent);
    assert!(!walked(&calls_since(&w, at), "Docs"), "{}", calls_since(&w, at));
}

#[test]
fn what_was_fetched_and_then_changed_here_goes_up_unless_drive_changed_too() {
    let mut w = World::new("fetched");
    // (the passes that sync a pair where deletions, renames and moves are not synced)
    w.config.sync_moves_and_deletions = false;
    World::put(w.remote("Docs/a.txt"), "alpha");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    // two new files on Drive: one was put there hours ago, one just now
    World::put(w.remote("Docs/old.txt"), "old");
    World::put(w.remote("Docs/fresh.txt"), "fresh");
    let hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 3600);
    fs::File::options().append(true).open(w.remote("Docs/old.txt")).unwrap().set_modified(hours_ago).unwrap();
    // the download fetches both and goes on for a while; meanwhile the person changes both
    w.ctl("linger", "3");
    std::thread::scope(|s| {
        let w = &w;
        s.spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !(w.local("Docs/old.txt").exists() && w.local("Docs/fresh.txt").exists()) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            std::thread::sleep(std::time::Duration::from_millis(400));
            World::put(w.local("Docs/old.txt"), "old, and more that was written here");
            World::put(w.local("Docs/fresh.txt"), "fresh, and more that was written here");
        });
        assert!(w.run_one().ok, "{}", w.log_text());
    });
    fs::remove_file(w.root.join("ctl/linger")).unwrap();
    // Drive's version is older than the download: what was written here goes up
    assert_eq!(World::read(w.remote("Docs/old.txt")), "old, and more that was written here", "{}", w.log_text());
    // Drive's version may be newer than the one that was fetched: it is not replaced
    assert_eq!(World::read(w.remote("Docs/fresh.txt")), "fresh", "{}", w.log_text());
    assert_eq!(World::read(w.local("Docs/fresh.txt")), "fresh, and more that was written here");
    assert_eq!(uploaded_files(&w), vec!["Docs/old.txt"]);
}

#[test]
fn nothing_is_uploaded_before_drive_was_asked_what_is_new() {
    let mut w = World::new("unsorted");
    // (the passes that sync a pair where deletions, renames and moves are not synced)
    w.config.sync_moves_and_deletions = false;
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/sub/b.txt"), "beta");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    // the folder is looked through while the person works in it, and then
    // Drive cannot say what is in one of its folders
    World::put(w.remote("Docs/sub/theirs.txt"), "theirs");
    w.ctl("slow", "2");
    w.ctl("fail-list", "sub\n");
    let at = mark(&w);
    std::thread::scope(|s| {
        let w = &w;
        s.spawn(move || {
            wait_for_call(w, at, "filesystem download");
            World::put(w.local("Docs/sub/mine.txt"), "mine");
            World::put(w.local("Docs/a.txt"), "alpha, edited");
        });
        let outcome = w.run_one();
        assert!(!outcome.ok && !outcome.stopped, "{outcome:?}");
        assert!(outcome.errors.iter().any(|e| e.contains("could not be asked")), "{:?}", outcome.errors);
    });
    fs::remove_file(w.root.join("ctl/slow")).unwrap();
    assert!(!calls_since(&w, at).contains("filesystem upload"), "{}", calls_since(&w, at));
    assert_eq!(World::read(w.local("Docs/sub/theirs.txt")), "theirs");
    assert!(w.log_text().contains("could not ask Drive what is in Docs/sub"), "{}", w.log_text());

    // Drive answers again: the folder is not fetched a second time, what the
    // person did goes up, and what came from Drive does not
    w.ctl("fail-list", "");
    World::tick();
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert!(!walked(&calls_since(&w, at), "Docs"), "{}", calls_since(&w, at));
    assert_eq!(World::read(w.remote("Docs/sub/mine.txt")), "mine", "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/a.txt")), "alpha, edited", "{}", w.log_text());
    assert_eq!(uploaded_files(&w), vec!["Docs/a.txt", "Docs/sub/mine.txt"]);
}

// ---------------------------------------------------------------------------
// Deletions, renames and moves (a pair that syncs both ways, once it has
// synced completely)
// ---------------------------------------------------------------------------

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;

use pds_core::cli::Cli;
use pds_core::links::{self, Decision, Held};

impl World {
    /// Proton's program, to change what is on Drive like a person does there.
    fn cli(&self) -> Cli {
        Cli::new(self.root.join("proton-drive"))
    }

    /// The id Drive has for the item at `rel`.
    fn uid(&self, rel: &str) -> String {
        self.cli().info(&format!("/my-files/{rel}")).unwrap()["uid"].as_str().unwrap().to_string()
    }

    /// Where a sync puts a file or folder of that name that it removes.
    fn trashed(&self, name: &str) -> PathBuf {
        self.root.join("trash/files").join(name)
    }

    fn preview(&self) -> engine::PairOutcome {
        let log = |msg: &str| self.log.lock().unwrap().push(msg.to_string());
        match engine::preview(&self.config, &self.state(), None, &Cancel::new(), &log) {
            RunResult::Done(mut outcomes) => outcomes.remove(0),
            other => panic!("unexpected {other:?}"),
        }
    }
}

fn ino(path: PathBuf) -> u64 {
    fs::metadata(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())).ino()
}

/// Every file (with what is in it) and folder below `dir`.
fn tree(dir: &Path) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        for entry in fs::read_dir(&at).unwrap().flatten() {
            let rel = entry.path().strip_prefix(dir).unwrap().display().to_string();
            if entry.path().is_dir() {
                found.insert(format!("{rel}/"), String::new());
                stack.push(entry.path());
            } else {
                found.insert(rel, String::from_utf8_lossy(&fs::read(entry.path()).unwrap_or_default()).into_owned());
            }
        }
    }
    found
}

/// What both sides hold; the same once they are in step.
fn both(w: &World) -> BTreeMap<String, String> {
    let (here, there) = (tree(&w.local("")), tree(&w.remote("")));
    assert_eq!(here, there, "{}", w.log_text());
    here
}

/// A sync that finds nothing to do asks Drive three things, and no more.
fn assert_quiet(w: &World, at: usize) {
    let calls = calls_since(w, at);
    let mut lines: Vec<&str> = calls.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["filesystem info /my-files -j", "filesystem list /trash -j", "filesystem size /my-files -j"], "{}", w.log_text());
}

fn quiet_run(w: &World) {
    let at = mark(w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.uploaded + outcome.fetched + outcome.renamed + outcome.removed + outcome.held_new == 0, "{outcome:?} {}", w.log_text());
    assert_quiet(w, at);
}

/// The first complete sync, and the sync after it, which looks through
/// Drive once and remembers which item is which.
fn settle(w: &World) {
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed + outcome.renamed + outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert!(w.state().join("links.json").exists(), "{}", w.log_text());
}

/// Makes every look at a Drive folder older than a day: the next sync looks
/// at each folder again (as it does, a part of them at a time).
fn age_looks(w: &World) {
    let file = w.state().join("links.json");
    let mut remembered: serde_json::Value = serde_json::from_str(&World::read(file.clone())).unwrap();
    let back = engine::FULL_WALK_SECS + 60;
    remembered["root_seen"] = (remembered["root_seen"].as_i64().unwrap() - back).into();
    for (_, node) in remembered["nodes"].as_object_mut().unwrap() {
        if let Some(seen) = node.get("l").and_then(serde_json::Value::as_i64) {
            node["l"] = (seen - back).into();
        }
    }
    fs::write(&file, remembered.to_string()).unwrap();
}

fn lists_by_id(calls: &str) -> usize {
    calls.lines().filter(|l| l.starts_with("filesystem list /my-files/uid~")).count()
}

#[test]
fn what_is_new_on_either_side_is_copied_and_little_else_is_asked() {
    let mut w = World::new("linked");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/deep/b.txt"), "beta");
    World::put(w.remote("Photos/p.jpg"), "jpeg");
    World::put(w.remote("top.txt"), "top");
    settle(&w);
    assert!(w.log_text().contains("remembered 4 file(s) and 3 folder(s) that are on both sides"), "{}", w.log_text());
    assert!(!w.calls().contains("filesystem upload"), "{}", w.calls());

    // 1: nothing changed anywhere
    quiet_run(&w);

    // 2: new on Drive in one folder: the folders on the way are listed, and the file is fetched by its id
    World::put(w.remote("Docs/deep/new.txt"), "new on Drive");
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 1 && outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    let calls = calls_since(&w, at);
    assert_eq!(World::read(w.local("Docs/deep/new.txt")), "new on Drive");
    assert!(calls.contains("filesystem list /my-files -j") && lists_by_id(&calls) == 2, "Docs and Docs/deep, not Photos: {calls}");
    let downloads: Vec<&str> = calls.lines().filter(|l| l.starts_with("filesystem download")).collect();
    assert_eq!(downloads.len(), 1, "{calls}");
    assert!(downloads[0].contains(" /my-files/uid~") && downloads[0].ends_with(&w.local("Docs/deep").display().to_string()), "{calls}");
    assert!(!calls.contains("filesystem upload"), "{calls}");
    quiet_run(&w);

    // 3: with "deleted here goes to Drive's trash" switched off, what is deleted here comes back
    World::tick();
    w.config.trash_on_drive = false;
    fs::remove_file(w.local("Photos/p.jpg")).unwrap();
    fs::remove_file(w.local("top.txt")).unwrap();
    fs::remove_dir_all(w.local("Docs/deep")).unwrap();
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 4 && outcome.removed + outcome.trashed_on_drive == 0, "{outcome:?} {}", w.log_text());
    assert!(!calls_since(&w, at).contains("filesystem trash"), "{}", calls_since(&w, at));
    assert_eq!(World::read(w.local("Docs/deep/new.txt")), "new on Drive");
    assert_eq!(World::read(w.local("top.txt")), "top");
    both(&w);
    quiet_run(&w);
    w.config.trash_on_drive = true;

    // 4: a changed file, and a new one in a new folder, go up; Drive's totals are accounted for
    World::tick();
    World::put(w.local("Docs/new/n.txt"), "new here");
    World::put(w.local("Docs/a.txt"), "alpha, edited");
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.uploaded == 2 && outcome.fetched == 0, "{outcome:?} {}", w.log_text());
    assert!(!calls_since(&w, at).contains("filesystem download"), "{}", calls_since(&w, at));
    assert_eq!(World::read(w.remote("Docs/a.txt")), "alpha, edited");
    both(&w);
    quiet_run(&w);

    // 5: with other names left out of the sync, what was remembered is void: all is looked through, nothing is removed
    w.config.pairs[0].exclude = vec!["*.bak".to_string()];
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed + outcome.held + outcome.renamed + outcome.uploaded + outcome.fetched == 0, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("the names that are not synced were changed"), "{}", w.log_text());
    assert_eq!(lists_by_id(&calls_since(&w, at)), 4, "{}", calls_since(&w, at));
    quiet_run(&w);
}

#[test]
fn what_is_deleted_on_drive_goes_to_the_trash_here() {
    let w = World::new("deleted");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/b.txt"), "beta");
    World::put(w.remote("Docs/sub/c.txt"), "gamma");
    World::put(w.remote("top.txt"), "top");
    settle(&w);

    // one file is moved to Drive's trash, another is deleted there for good
    w.cli().trash("/my-files/Docs/a.txt").unwrap();
    fs::remove_file(w.remote("Docs/b.txt")).unwrap();
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 2 && outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert!(!w.local("Docs/a.txt").exists() && !w.local("Docs/b.txt").exists());
    // ... into the desktop's trash, from where they can be brought back
    assert_eq!(World::read(w.trashed("a.txt")), "alpha");
    assert_eq!(World::read(w.trashed("b.txt")), "beta");
    let record = World::read(w.root.join("trash/info/a.txt.trashinfo"));
    assert!(record.contains(&format!("Path={}", w.local("Docs/a.txt").display())), "{record}");
    assert!(w.log_text().contains("moved to the trash (moved to Drive's trash): Docs/a.txt"), "{}", w.log_text());
    assert!(w.log_text().contains("moved to the trash (deleted on Drive): Docs/b.txt"), "{}", w.log_text());
    let calls = calls_since(&w, at);
    assert!(!calls.contains("filesystem upload") && !calls.contains("filesystem download"), "{calls}");
    assert_eq!(World::read(w.local("Docs/sub/c.txt")), "gamma");
    let entry = history::load(&w.state()).pop().unwrap();
    assert!(entry.summary().contains("2 moved to the trash (deleted on Drive)"), "{}", entry.summary());
    quiet_run(&w);

    // a file that was changed here since stays, and goes to Drive again
    World::tick();
    World::put(w.local("Docs/sub/c.txt"), "gamma, and more");
    fs::remove_file(w.remote("Docs/sub/c.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 0 && outcome.uploaded == 1, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("Docs/sub/c.txt was deleted on Drive, but changed here since: it stays, and is sent to Drive again"), "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/sub/c.txt")), "gamma, and more");
    assert!(!w.trashed("c.txt").exists());
    quiet_run(&w);

    // what is put back from Drive's trash comes back here
    w.cli().restore("/trash/a.txt").unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 1, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.local("Docs/a.txt")), "alpha");
    both(&w);
    quiet_run(&w);

    // a file deleted here goes to Drive's trash, and is not deleted for good
    World::tick();
    fs::remove_file(w.local("top.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 0 && outcome.trashed_on_drive == 1, "{outcome:?} {}", w.log_text());
    assert!(!w.local("top.txt").exists() && !w.remote("top.txt").exists());
    assert!(in_drives_trash(&w).contains(&"top.txt".to_string()) && !w.calls().contains("filesystem delete"), "{}", w.calls());
    both(&w);
    quiet_run(&w);
}

/// The names of what is in Drive's trash.
fn in_drives_trash(w: &World) -> Vec<String> {
    let mut names: Vec<String> = w.cli().list("/trash").unwrap().iter().filter_map(pds_core::cli::node_name).collect();
    names.sort();
    names
}

fn trash_calls(calls: &str) -> usize {
    calls.lines().filter(|l| l.starts_with("filesystem trash ")).count()
}

#[test]
fn what_is_deleted_here_goes_to_drives_trash() {
    let w = World::new("gonehere");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/deep/b.txt"), "beta");
    World::put(w.remote("Docs/deep/more/c.txt"), "gamma");
    World::put(w.remote("Keep/k.txt"), "k");
    World::put(w.remote("top.txt"), "top");
    settle(&w);

    // a file and a folder: each goes as one item, by its id, and nothing is fetched or deleted for good
    World::tick();
    fs::remove_file(w.local("top.txt")).unwrap();
    fs::remove_dir_all(w.local("Docs/deep")).unwrap();
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 3 && outcome.fetched + outcome.removed + outcome.held + outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    let calls = calls_since(&w, at);
    assert!(trash_calls(&calls) == 2 && calls.lines().filter(|l| l.starts_with("filesystem trash")).all(|l| l.contains(" /my-files/uid~")), "{calls}");
    assert!(!calls.contains("filesystem download") && !calls.contains("filesystem delete") && !calls.contains("empty-trash"), "{calls}");
    assert_eq!(in_drives_trash(&w), ["deep", "top.txt"]);
    assert!(!w.remote("top.txt").exists() && !w.remote("Docs/deep").exists() && w.remote("Docs/a.txt").exists());
    assert!(w.log_text().contains("moved to Drive's trash (deleted here): top.txt"), "{}", w.log_text());
    assert!(w.log_text().contains("moved to Drive's trash (deleted here): Docs/deep (folder, 2 file(s))"), "{}", w.log_text());
    assert!(w.log_text().contains("changes: 3 moved to Drive's trash (deleted here)"), "{}", w.log_text());
    assert!(!w.root.join("trash/files").exists(), "nothing went to the trash of this computer");
    let listed = shown(&w);
    assert!(listed.contains(&("top.txt".to_string(), "trashed to Drive".to_string())), "{listed:?}");
    assert!(listed.contains(&("Docs/deep".to_string(), "trashed to Drive".to_string())), "{listed:?}");
    assert_eq!(history::load(&w.state()).last().unwrap().summary(), "3 moved to Drive's trash (deleted here)");
    both(&w);
    quiet_run(&w);

    // put back from Drive's trash, it comes back here
    w.cli().restore("/trash/top.txt").unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 1 && outcome.trashed_on_drive == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.local("top.txt")), "top");
    both(&w);
    quiet_run(&w);

    // a file made here and sent, then deleted here; and one that was edited here, sent, and deleted
    World::tick();
    World::put(w.local("Docs/new.txt"), "new here");
    World::put(w.local("Docs/a.txt"), "alpha, edited here");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.uploaded == 2, "{outcome:?} {}", w.log_text());
    both(&w);
    World::tick();
    fs::remove_file(w.local("Docs/new.txt")).unwrap();
    fs::remove_file(w.local("Docs/a.txt")).unwrap();
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 2 && outcome.fetched == 0, "{outcome:?} {}", w.log_text());
    assert!(!calls_since(&w, at).contains("filesystem download"), "{}", calls_since(&w, at));
    assert_eq!(in_drives_trash(&w), ["a.txt", "deep", "new.txt"]);
    both(&w);
    quiet_run(&w);

    // deleted on both sides: nothing is left to do, and nothing fails
    World::tick();
    fs::remove_file(w.local("Keep/k.txt")).unwrap();
    fs::remove_file(w.remote("Keep/k.txt")).unwrap();
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive + outcome.removed + outcome.fetched + outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(trash_calls(&calls_since(&w, at)), 0);
    both(&w);
    quiet_run(&w);

    // an empty folder
    World::tick();
    fs::remove_dir(w.local("Keep")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 0 && !w.remote("Keep").exists(), "{outcome:?} {}", w.log_text());
    assert!(in_drives_trash(&w).contains(&"Keep".to_string()));
    both(&w);
    quiet_run(&w);
}

#[test]
fn what_drive_changed_since_is_not_moved_to_its_trash() {
    let w = World::new("gonechanged");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/r.txt"), "renamed there");
    World::put(w.remote("Old/x.txt"), "x");
    World::put(w.remote("Old/in/y.txt"), "y");
    World::put(w.remote("Plain/p.txt"), "p");
    World::put(w.remote("Plain/q.txt"), "q");
    settle(&w);

    // deleted here, but Drive has a newer version: that one comes
    World::tick();
    fs::remove_file(w.local("Docs/a.txt")).unwrap();
    World::put(w.remote("Docs/a.txt"), "alpha, newer on Drive");
    // deleted here, but renamed on Drive: it comes under its new name
    fs::remove_file(w.local("Docs/r.txt")).unwrap();
    fs::rename(w.remote("Docs/r.txt"), w.remote("Docs/r2.txt")).unwrap();
    // a folder deleted here, into which Drive got a file that never was here: all of it comes back
    fs::remove_dir_all(w.local("Old")).unwrap();
    World::put(w.remote("Old/in/new.txt"), "new on Drive");
    // a folder deleted here, in which Drive has a newer version of one file
    fs::remove_dir_all(w.local("Plain")).unwrap();
    World::put(w.remote("Plain/q.txt"), "q, newer on Drive");
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 0 && outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(trash_calls(&calls_since(&w, at)), 0, "{}", calls_since(&w, at));
    assert!(in_drives_trash(&w).is_empty());
    assert_eq!(World::read(w.local("Docs/a.txt")), "alpha, newer on Drive");
    assert_eq!(World::read(w.local("Docs/r2.txt")), "renamed there");
    assert_eq!(World::read(w.local("Old/in/new.txt")), "new on Drive");
    assert_eq!(World::read(w.local("Old/x.txt")), "x");
    assert_eq!(World::read(w.local("Plain/q.txt")), "q, newer on Drive");
    let log = w.log_text();
    assert!(log.contains("Docs/a.txt was deleted here, but Drive has a newer version of Docs/a.txt: it is fetched again"), "{log}");
    assert!(log.contains("Old was deleted here, but Drive has Old/in/new.txt, which was not here: it is fetched again"), "{log}");
    assert!(log.contains("Plain was deleted here, but Drive has a newer version of Plain/q.txt: it is fetched again"), "{log}");
    both(&w);
    quiet_run(&w);

    // a file that was changed here, could not be sent, and is then deleted: Drive's copy, the version from before, goes to its trash
    World::tick();
    World::put(w.local("Plain/p.txt"), "p, edited here");
    w.ctl("fail-upload", "Plain\n");
    let outcome = w.run_one();
    assert!(!outcome.ok, "{outcome:?} {}", w.log_text());
    w.ctl("fail-upload", "");
    fs::remove_file(w.local("Plain/p.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 1 && outcome.fetched == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(in_drives_trash(&w), ["p.txt"]);
    both(&w);
    quiet_run(&w);
}

#[test]
fn many_deletions_here_wait_for_the_person() {
    let mut w = World::new("gonelimit");
    w.config.removal_limit = 2;
    for i in 0..5 {
        World::put(w.remote(&format!("Docs/f{i}.txt")), &format!("f{i}"));
    }
    for i in 0..3 {
        World::put(w.remote(&format!("Album/in/g{i}.txt")), &format!("g{i}"));
    }
    World::put(w.remote("Keep/k.txt"), "k");
    settle(&w);

    // four files at once, with a limit of two: none goes, none comes back
    World::tick();
    for i in 0..4 {
        fs::remove_file(w.local(&format!("Docs/f{i}.txt"))).unwrap();
    }
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 0 && outcome.fetched == 0 && outcome.held == 4 && outcome.held_new == 4, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("4 file(s) were deleted here: more than 2 at once, so none is moved to Drive's trash until you say so"), "{}", w.log_text());
    assert!(w.log_text().contains("4 file(s) that were deleted here are still on Drive"), "{}", w.log_text());
    assert_eq!(trash_calls(&calls_since(&w, at)), 0);
    assert!((0..5).all(|i| w.remote(&format!("Docs/f{i}.txt")).exists()) && in_drives_trash(&w).is_empty());
    let held = Held::load(&w.state()).items;
    assert!(held.len() == 4 && held.iter().all(|item| item.gone_here && !item.proven && !item.dir && item.files == 1), "{held:?}");
    // it stays so, and Drive is not asked about them again
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 4 && outcome.held_new == 0 && outcome.fetched + outcome.trashed_on_drive == 0, "{outcome:?} {}", w.log_text());
    assert_quiet(&w, at);

    // one comes back, the others go to Drive's trash
    assert_eq!(links::decide(&w.state(), Decision::Keep, &["Docs/f0.txt".to_string()]).unwrap(), 1);
    assert_eq!(links::decide(&w.state(), Decision::Remove, &[]).unwrap(), 3);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 3 && outcome.fetched == 1 && outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.local("Docs/f0.txt")), "f0");
    assert_eq!(in_drives_trash(&w), ["f1.txt", "f2.txt", "f3.txt"]);
    both(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 0 && outcome.fetched + outcome.trashed_on_drive == 0 && Held::load(&w.state()).items.is_empty(), "{outcome:?} {}", w.log_text());
    quiet_run(&w);

    // a folder with more files than the limit is asked about as one item
    World::tick();
    fs::remove_dir_all(w.local("Album")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 0 && outcome.fetched == 0 && outcome.held == 3, "{outcome:?} {}", w.log_text());
    let held = Held::load(&w.state()).items;
    assert!(held.len() == 1 && held[0].gone_here && held[0].dir && held[0].files == 3 && held[0].path == "Album", "{held:?}");
    assert!(w.remote("Album/in/g0.txt").exists() && !w.local("Album").exists());
    // made again here by the person: it is not asked about any longer, and nothing goes to Drive's trash
    fs::create_dir_all(w.local("Album/in")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 0 && Held::load(&w.state()).items.iter().all(|item| item.path != "Album"), "{outcome:?} {}", w.log_text());
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 0, "{outcome:?} {}", w.log_text());
    assert!(in_drives_trash(&w).len() == 3 && w.remote("Album/in/g0.txt").exists(), "{}", w.log_text());

    // said yes to: it goes as one item
    World::tick();
    fs::remove_dir_all(w.local("Album")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 3 && outcome.trashed_on_drive == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(links::decide(&w.state(), Decision::Remove, &[]).unwrap(), 1);
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 0 && outcome.trashed_on_drive == 3, "{outcome:?} {}", w.log_text());
    assert_eq!(trash_calls(&calls_since(&w, at)), 1);
    assert!(!w.remote("Album").exists() && in_drives_trash(&w).contains(&"Album".to_string()));
    both(&w);
    quiet_run(&w);

    // as many as the limit go without a question
    World::tick();
    fs::remove_file(w.local("Docs/f4.txt")).unwrap();
    fs::remove_file(w.local("Keep/k.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 2 && outcome.held == 0, "{outcome:?} {}", w.log_text());
    both(&w);
    quiet_run(&w);
}

#[test]
fn nothing_goes_to_drives_trash_where_a_deletion_is_not_sure() {
    let w = World::new("gonesure");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/b.txt"), "beta");
    World::put(w.remote("Locked/l.txt"), "l");
    World::put(w.remote("Busy/z.txt"), "z");
    settle(&w);

    // a dry run tells, and changes nothing
    World::tick();
    fs::remove_file(w.local("Busy/z.txt")).unwrap();
    let at = mark(&w);
    let outcome = w.preview();
    assert!(outcome.ok, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("move to Drive's trash (deleted here): Busy/z.txt (1 file(s))"), "{}", w.log_text());
    assert!(trash_calls(&calls_since(&w, at)) == 0 && w.remote("Busy/z.txt").exists());

    // Drive refuses: the sync fails, nothing is fetched back, and the next sync does it
    w.ctl("fail-trash", "z.txt\n");
    let outcome = w.run_one();
    assert!(!outcome.ok && outcome.trashed_on_drive == 0 && outcome.fetched == 0, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("could not move Busy/z.txt to Drive's trash: Drive refused it: Drive is busy"), "{}", w.log_text());
    assert!(w.remote("Busy/z.txt").exists() && !w.local("Busy/z.txt").exists());
    w.ctl("fail-trash", "");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 1, "{outcome:?} {}", w.log_text());
    both(&w);
    quiet_run(&w);

    // a folder that cannot be read here: nothing is known about what is in it
    World::tick();
    fs::set_permissions(w.local("Locked"), std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let at = mark(&w);
    let _ = w.run_one();
    fs::set_permissions(w.local("Locked"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert_eq!(trash_calls(&calls_since(&w, at)), 0, "{}", w.log_text());
    assert!(w.remote("Locked/l.txt").exists());
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 0, "{outcome:?} {}", w.log_text());
    both(&w);

    // A folder that is not the one that was synced (replaced, or its disk
    // is not connected): what is gone from it is asked about, however few.
    World::tick();
    fs::rename(w.local("Docs"), w.root.join("docs-elsewhere")).unwrap();
    fs::create_dir(w.local("Docs")).unwrap();
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 0 && outcome.fetched == 0 && outcome.held == 2, "{outcome:?} {}", w.log_text());
    assert_eq!(trash_calls(&calls_since(&w, at)), 0);
    assert!(w.log_text().contains("is gone from a folder that is not the one that was synced before"), "{}", w.log_text());
    assert!(w.remote("Docs/a.txt").exists() && w.remote("Docs/b.txt").exists());
    // fetched again on the person's word
    assert_eq!(links::decide(&w.state(), Decision::Keep, &[]).unwrap(), 2);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 2 && outcome.trashed_on_drive == 0, "{outcome:?} {}", w.log_text());
    both(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 0, "{outcome:?} {}", w.log_text());
    // and from then on it is the folder: a file deleted in it goes to Drive's trash
    World::tick();
    fs::remove_file(w.local("Docs/b.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.trashed_on_drive == 1 && outcome.held == 0, "{outcome:?} {}", w.log_text());
    both(&w);
    quiet_run(&w);
}

#[test]
fn a_folder_deleted_on_drive_goes_with_what_did_not_change_in_it() {
    let w = World::new("delfolder");
    for (rel, text) in [
        ("Keep/k.txt", "k"),
        ("Gone/a.txt", "a"),
        ("Gone/sub/b.txt", "b"),
        ("Gone/sub/deep/c.txt", "c"),
        ("Mixed/old.txt", "old"),
        ("Mixed/edited.txt", "as on Drive"),
        ("Mixed/sub/x.txt", "x"),
    ] {
        World::put(w.remote(rel), text);
    }
    settle(&w);
    World::tick();

    // one folder goes to Drive's trash, another is deleted for good, with a
    // file that was changed here meanwhile and one that is new here
    w.cli().trash("/my-files/Gone").unwrap();
    fs::remove_dir_all(w.remote("Mixed")).unwrap();
    World::put(w.local("Mixed/edited.txt"), "edited here");
    World::put(w.local("Mixed/new-here.txt"), "new here");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 5 && outcome.uploaded == 2, "{outcome:?} {}", w.log_text());
    // nothing in it but what Drive deleted: the folder goes as one item
    assert!(!w.local("Gone").exists());
    assert_eq!(World::read(w.trashed("Gone/sub/deep/c.txt")), "c");
    assert_eq!(World::read(w.trashed("Gone/a.txt")), "a");
    assert!(w.root.join("trash/info/Gone.trashinfo").exists());
    // the other one: file by file; what changed here or is new stays, and is on Drive again
    assert_eq!(World::read(w.trashed("old.txt")), "old");
    assert_eq!(World::read(w.trashed("x.txt")), "x");
    assert!(!w.local("Mixed/old.txt").exists() && !w.local("Mixed/sub").exists());
    assert_eq!(World::read(w.remote("Mixed/edited.txt")), "edited here");
    assert_eq!(World::read(w.remote("Mixed/new-here.txt")), "new here");
    assert!(!w.remote("Mixed/old.txt").exists() && !w.remote("Gone").exists());
    assert_eq!(World::read(w.local("Keep/k.txt")), "k");
    both(&w);
    quiet_run(&w);
}

#[test]
fn a_file_that_is_not_on_drive_at_the_first_look_waits_for_the_person() {
    let w = World::new("held");
    World::put(w.remote("Auth/keep.txt"), "keep");
    World::put(w.remote("Auth/exported.csv"), "secret");
    World::put(w.remote("Other/o.txt"), "o");
    // synced completely, by a version that did not remember which item is which
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();
    // then the file is deleted on Drive, for good
    fs::remove_file(w.remote("Auth/exported.csv")).unwrap();

    // Nothing proves that it was deleted there: it is neither removed nor sent again
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 1 && outcome.held_new == 1 && outcome.removed == 0 && outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.local("Auth/exported.csv")), "secret");
    assert!(!w.remote("Auth/exported.csv").exists() && uploaded_files(&w).is_empty(), "{}", w.calls());
    let held = Held::load(&w.state());
    assert_eq!(held.items.len(), 1);
    assert!(held.items[0].path == "Auth/exported.csv" && !held.items[0].proven && held.files() == 1, "{held:?}");
    assert!(w.log_text().contains("1 file(s) here are not on Drive any more. They are neither removed nor uploaded until you decide"), "{}", w.log_text());
    let entry = history::load(&w.state()).pop().unwrap();
    assert!(entry.summary().contains("1 file(s) wait for your decision"), "{}", entry.summary());

    // ... however often it syncs, and the person is told once
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 1 && outcome.held_new == 0, "{outcome:?}");
    assert_quiet(&w, at);

    // ... also when the file is renamed or moved meanwhile, or changed
    World::tick();
    let inode = ino(w.local("Auth/exported.csv"));
    fs::rename(w.local("Auth/exported.csv"), w.local("Other/moved.csv")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 1 && outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(Held::load(&w.state()).items[0].path, "Other/moved.csv");
    World::put(w.local("Other/moved.csv"), "secret, and more");
    assert_eq!(ino(w.local("Other/moved.csv")), inode);
    fs::rename(w.local("Other/moved.csv"), w.local("Other/again.csv")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 1 && outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(Held::load(&w.state()).items[0].path, "Other/again.csv");
    assert!(uploaded_files(&w).is_empty(), "{:?}", uploaded_files(&w));

    // "remove": but it changed since the person was asked, so they are asked again about what it is now
    assert_eq!(links::decide(&w.state(), Decision::Remove, &[]).unwrap(), 1);
    assert!(links::undecided(&w.state()).is_empty());
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 1 && outcome.removed == 0, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("Other/again.csv changed since you were asked: it stays until you decide again"), "{}", w.log_text());
    assert_eq!(World::read(w.local("Other/again.csv")), "secret, and more");
    assert_eq!(links::undecided(&w.state()).len(), 1);

    // "remove" again: it goes to the trash, and never to Drive
    assert_eq!(links::decide(&w.state(), Decision::Remove, &[]).unwrap(), 1);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 0 && outcome.removed == 1 && outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    assert!(!w.local("Other/again.csv").exists());
    assert_eq!(World::read(w.trashed("again.csv")), "secret, and more");
    assert!(!w.state().join("held.json").exists() && uploaded_files(&w).is_empty());
    assert!(tree(&w.remote("")).keys().all(|path| !path.ends_with(".csv")), "{:?}", tree(&w.remote("")));
    both(&w);
    quiet_run(&w);
}

#[test]
fn a_held_file_the_person_keeps_goes_to_drive_again() {
    let w = World::new("heldkeep");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/gone.txt"), "was deleted on Drive");
    World::put(w.remote("Docs/gone-too.txt"), "this one too");
    World::put(w.local("Only/here/x.txt"), "never on Drive");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();
    fs::remove_file(w.remote("Docs/gone.txt")).unwrap();
    fs::remove_file(w.remote("Docs/gone-too.txt")).unwrap();
    // (a folder that is only here, with a file of before the last sync: Drive had it then)
    fs::remove_dir_all(w.remote("Only")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 3 && outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    let mut paths: Vec<String> = links::undecided(&w.state()).into_iter().map(|item| item.path).collect();
    paths.sort();
    assert_eq!(paths, ["Docs/gone-too.txt", "Docs/gone.txt", "Only/here/x.txt"]);

    // one is kept, one is removed, one is left for later
    assert_eq!(links::decide(&w.state(), Decision::Keep, &["Docs/gone.txt".to_string()]).unwrap(), 1);
    assert_eq!(links::decide(&w.state(), Decision::Remove, &["Only/here/x.txt".to_string()]).unwrap(), 1);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 1 && outcome.uploaded == 1 && outcome.removed == 1, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/gone.txt")), "was deleted on Drive");
    assert_eq!(World::read(w.trashed("x.txt")), "never on Drive");
    assert!(!w.local("Only").exists(), "the folders that were only here, and are empty now, go as well");
    assert_eq!(World::read(w.local("Docs/gone-too.txt")), "this one too");
    assert!(!w.remote("Docs/gone-too.txt").exists());
    assert_eq!(links::undecided(&w.state()).len(), 1);

    // the one that is left appears on Drive again (put there by another device): nothing to decide any more
    World::put(w.remote("Docs/gone-too.txt"), "this one too");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 0 && outcome.removed == 0, "{outcome:?} {}", w.log_text());
    assert!(!w.state().join("held.json").exists());
    both(&w);
    quiet_run(&w);
}

const MOVES_TREE: [(&str, &str); 6] =
    [("Docs/a.txt", "alpha"), ("Docs/b.txt", "beta"), ("Docs/sub/c.txt", "gamma"), ("Other/o.txt", "omega"), ("Folder/x.txt", "x"), ("Folder/in/y.txt", "y")];

fn no_copies_kept_apart(w: &World) {
    assert!(tree(&w.local("")).keys().all(|path| !path.contains("kept apart")), "{:?} {}", tree(&w.local("")), w.log_text());
}

#[test]
fn what_is_renamed_or_moved_on_drive_is_renamed_or_moved_here() {
    let w = World::new("drivemoves");
    for (rel, text) in MOVES_TREE {
        World::put(w.remote(rel), text);
    }
    settle(&w);
    let inode: BTreeMap<&str, u64> = MOVES_TREE.iter().map(|(rel, _)| (*rel, ino(w.local(rel)))).collect();
    let folder = ino(w.local("Folder"));

    // a file is renamed, one is moved, a folder is renamed, and a file is moved into it under another name
    fs::rename(w.remote("Docs/a.txt"), w.remote("Docs/a-renamed.txt")).unwrap();
    fs::rename(w.remote("Docs/sub/c.txt"), w.remote("Other/c.txt")).unwrap();
    fs::rename(w.remote("Folder"), w.remote("Renamed")).unwrap();
    fs::rename(w.remote("Docs/b.txt"), w.remote("Renamed/in/b2.txt")).unwrap();
    // None of it changes what the Drive folder holds in all. It is found when
    // the folders are looked at (each of them once a day), or at once by `sync --full`.
    quiet_run(&w);
    engine::forget_seen(&w.state(), "default");
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.renamed == 4 && outcome.fetched + outcome.uploaded + outcome.removed + outcome.held == 0, "{outcome:?} {}", w.log_text());
    let calls = calls_since(&w, at);
    assert!(!calls.contains("filesystem download") && !calls.contains("filesystem upload"), "{calls}");
    // the very files and folders, not copies of them
    assert_eq!(ino(w.local("Docs/a-renamed.txt")), inode["Docs/a.txt"]);
    assert_eq!(ino(w.local("Other/c.txt")), inode["Docs/sub/c.txt"]);
    assert_eq!(ino(w.local("Renamed")), folder);
    assert_eq!(ino(w.local("Renamed/in/b2.txt")), inode["Docs/b.txt"]);
    assert_eq!(ino(w.local("Renamed/x.txt")), inode["Folder/x.txt"]);
    both(&w);
    assert!(w.log_text().contains("renamed here as on Drive: Folder -> Renamed"), "{}", w.log_text());
    assert!(!w.state().join("look-through-all").exists());
    quiet_run(&w);

    // two files swap their names
    for (from, to) in [("Other/o.txt", "Other/tmp"), ("Other/c.txt", "Other/o.txt"), ("Other/tmp", "Other/c.txt")] {
        fs::rename(w.remote(from), w.remote(to)).unwrap();
    }
    // ... and so do two folders, with a file renamed in one of them
    for (from, to) in [("Renamed", "Tmp"), ("Docs", "Renamed"), ("Tmp", "Docs"), ("Docs/x.txt", "Docs/x2.txt")] {
        fs::rename(w.remote(from), w.remote(to)).unwrap();
    }
    quiet_run(&w);
    age_looks(&w);
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.renamed == 5 && outcome.fetched + outcome.uploaded + outcome.removed + outcome.held == 0, "{outcome:?} {}", w.log_text());
    let calls = calls_since(&w, at);
    assert!(!calls.contains("filesystem download") && !calls.contains("filesystem upload"), "{calls}");
    assert_eq!(World::read(w.local("Other/o.txt")), "gamma");
    assert_eq!(World::read(w.local("Other/c.txt")), "omega");
    assert_eq!((ino(w.local("Other/o.txt")), ino(w.local("Other/c.txt"))), (inode["Docs/sub/c.txt"], inode["Other/o.txt"]));
    assert_eq!(ino(w.local("Docs")), folder);
    assert_eq!(ino(w.local("Docs/x2.txt")), inode["Folder/x.txt"]);
    assert_eq!(World::read(w.local("Renamed/a-renamed.txt")), "alpha");
    both(&w);
    no_copies_kept_apart(&w);
    quiet_run(&w);

    // Drive gives a file the name that a new file here took meanwhile: that
    // one gets a name of its own, and goes to Drive as well
    World::tick();
    fs::rename(w.remote("Other/o.txt"), w.remote("Other/taken.txt")).unwrap();
    World::put(w.local("Other/taken.txt"), "made here");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.renamed == 1 && outcome.uploaded == 1 && outcome.removed == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.local("Other/taken.txt")), "gamma");
    let all = both(&w);
    let apart: Vec<(&String, &String)> = all.iter().filter(|(path, _)| path.contains("kept apart")).collect();
    assert!(apart.len() == 1 && apart[0].0.starts_with("Other/taken (kept apart ") && apart[0].0.ends_with(").txt") && apart[0].1 == "made here", "{apart:?}");
    quiet_run(&w);

    // a folder that Drive renames while a new file here waits to go into it gets its new name first
    World::tick();
    fs::rename(w.remote("Renamed"), w.remote("Papers")).unwrap();
    World::put(w.local("Renamed/sub/fresh.txt"), "fresh");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.renamed == 1 && outcome.uploaded == 1, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.remote("Papers/sub/fresh.txt")), "fresh");
    assert!(!w.remote("Renamed").exists() && !w.local("Renamed").exists());
    both(&w);
    quiet_run(&w);
}

#[test]
fn what_is_renamed_or_moved_here_is_renamed_or_moved_on_drive() {
    let w = World::new("localmoves");
    for (rel, text) in MOVES_TREE {
        World::put(w.remote(rel), text);
    }
    settle(&w);
    let id: BTreeMap<&str, String> = MOVES_TREE.iter().map(|(rel, _)| (*rel, w.uid(rel))).collect();
    let folder = w.uid("Folder");
    World::tick();

    // a file is renamed, one is moved, a folder is renamed, and a file is moved into folders that are new
    fs::rename(w.local("Docs/a.txt"), w.local("Docs/a2.txt")).unwrap();
    fs::rename(w.local("Docs/sub/c.txt"), w.local("Other/c.txt")).unwrap();
    fs::rename(w.local("Folder"), w.local("Local name")).unwrap();
    fs::create_dir_all(w.local("New/deep")).unwrap();
    fs::rename(w.local("Docs/b.txt"), w.local("New/deep/b.txt")).unwrap();
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.renamed == 4 && outcome.fetched + outcome.uploaded + outcome.removed + outcome.held == 0, "{outcome:?} {}", w.log_text());
    let calls = calls_since(&w, at);
    assert!(!calls.contains("filesystem download") && !calls.contains("filesystem upload"), "{calls}");
    // the Activity list tells of each of them: what it was, and that it went to Drive
    let listed = shown(&w);
    assert!(listed.contains(&("Docs/a2.txt".into(), "renamed to Drive, was Docs/a.txt".into())), "{listed:?}");
    assert!(listed.contains(&("Other/c.txt".into(), "moved to Drive, was Docs/sub/c.txt".into())), "{listed:?}");
    assert!(listed.contains(&("Local name".into(), "renamed to Drive, was Folder".into())), "{listed:?}");
    assert!(listed.contains(&("New/deep/b.txt".into(), "moved to Drive, was Docs/b.txt".into())), "{listed:?}");
    // (the files fetched before are listed where they are now, each once)
    assert!(listed.contains(&("Local name/x.txt".into(), "copied from Drive".into())) && !listed.iter().any(|(path, _)| path.starts_with("Folder/") || path == "Docs/a.txt"), "{listed:?}");
    // the very items on Drive, not new ones
    assert_eq!(w.uid("Docs/a2.txt"), id["Docs/a.txt"]);
    assert_eq!(w.uid("Other/c.txt"), id["Docs/sub/c.txt"]);
    assert_eq!(w.uid("Local name"), folder);
    assert_eq!(w.uid("Local name/in/y.txt"), id["Folder/in/y.txt"]);
    assert_eq!(w.uid("New/deep/b.txt"), id["Docs/b.txt"]);
    both(&w);
    assert!(w.log_text().contains("renamed on Drive as here: Folder -> Local name"), "{}", w.log_text());
    quiet_run(&w);

    // a file is renamed here to a name that a new file on Drive took meanwhile: both are kept
    World::tick();
    World::put(w.remote("Docs/taken.txt"), "new on Drive");
    fs::rename(w.local("Docs/a2.txt"), w.local("Docs/taken.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed + outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.local("Docs/taken.txt")), "new on Drive");
    assert_eq!(World::read(w.local("Docs/a2.txt")), "alpha", "Drive's copy keeps its name, and comes back");
    assert_eq!(w.uid("Docs/a2.txt"), id["Docs/a.txt"]);
    let all = both(&w);
    let apart: Vec<(&String, &String)> = all.iter().filter(|(path, _)| path.contains("kept apart")).collect();
    assert!(apart.len() == 1 && apart[0].0.starts_with("Docs/taken (kept apart ") && apart[0].1 == "alpha", "{apart:?}");
    quiet_run(&w);

    // a file that was deleted on Drive and renamed here meanwhile stays, as a new file
    World::tick();
    fs::remove_file(w.remote("Other/c.txt")).unwrap();
    fs::rename(w.local("Other/c.txt"), w.local("Other/mine.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 0 && outcome.uploaded == 1, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.remote("Other/mine.txt")), "gamma");
    assert!(!w.trashed("c.txt").exists() && !w.trashed("mine.txt").exists());
    both(&w);
    quiet_run(&w);

    // a folder renamed here, with a file changed and a file renamed inside it
    World::tick();
    fs::rename(w.local("Local name"), w.local("Again")).unwrap();
    World::put(w.local("Again/x.txt"), "x, edited");
    fs::rename(w.local("Again/in/y.txt"), w.local("Again/in/y2.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.renamed == 2 && outcome.uploaded == 1 && outcome.fetched == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(w.uid("Again"), folder);
    assert_eq!(w.uid("Again/x.txt"), id["Folder/x.txt"]);
    assert_eq!(w.uid("Again/in/y2.txt"), id["Folder/in/y.txt"]);
    assert_eq!(World::read(w.remote("Again/x.txt")), "x, edited");
    both(&w);
    quiet_run(&w);
}

#[test]
fn many_deletions_at_once_wait_for_the_person() {
    let mut w = World::new("limit");
    w.config.removal_limit = 2;
    for i in 0..5 {
        World::put(w.remote(&format!("Docs/f{i}.txt")), &format!("f{i}"));
    }
    World::put(w.remote("Keep/k.txt"), "k");
    settle(&w);

    for i in 0..4 {
        fs::remove_file(w.remote(&format!("Docs/f{i}.txt"))).unwrap();
    }
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 0 && outcome.held == 4 && outcome.held_new == 4, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("Drive no longer has 4 file(s) that are here: more than 2 at once, so none is removed until you say so"), "{}", w.log_text());
    assert!((0..5).all(|i| w.local(&format!("Docs/f{i}.txt")).exists()));
    assert!(Held::load(&w.state()).items.iter().all(|item| item.proven) && !w.root.join("trash/files").exists());
    // it stays so, and nothing of it goes to Drive
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held == 4 && outcome.held_new == 0 && outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    assert_quiet(&w, at);

    // one is kept, the others go
    assert_eq!(links::decide(&w.state(), Decision::Keep, &["Docs/f0.txt".to_string()]).unwrap(), 1);
    assert_eq!(links::decide(&w.state(), Decision::Remove, &[]).unwrap(), 3);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 3 && outcome.uploaded == 1 && outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/f0.txt")), "f0");
    assert!((1..4).all(|i| World::read(w.trashed(&format!("f{i}.txt"))) == format!("f{i}")));
    both(&w);
    quiet_run(&w);

    // as many as the limit go without a question
    fs::remove_file(w.remote("Docs/f4.txt")).unwrap();
    fs::remove_file(w.remote("Keep/k.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 2 && outcome.held == 0, "{outcome:?} {}", w.log_text());
    both(&w);
}

#[test]
fn what_is_moved_out_of_the_synced_drive_folder_is_gone_like_what_is_deleted() {
    let mut w = World::new("movedout");
    w.config.pairs[0].remote = "/my-files/Synced".to_string();
    World::put(w.remote("Synced/a.txt"), "alpha");
    World::put(w.remote("Synced/sub/b.txt"), "beta");
    World::put(w.remote("Synced/stays.txt"), "stays");
    World::put(w.remote("Elsewhere/e.txt"), "not synced");
    settle(&w);
    assert!(w.local("sub/b.txt").exists() && !w.local("Elsewhere").exists() && !w.local("e.txt").exists());

    fs::rename(w.remote("Synced/a.txt"), w.remote("Elsewhere/a.txt")).unwrap();
    fs::rename(w.remote("Synced/sub"), w.remote("Elsewhere/sub")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 2 && outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("moved to the trash (moved out of the synced folder on Drive): a.txt"), "{}", w.log_text());
    assert_eq!(World::read(w.trashed("a.txt")), "alpha");
    assert_eq!(World::read(w.trashed("sub/b.txt")), "beta");
    assert_eq!(World::read(w.local("stays.txt")), "stays");
    assert_eq!(World::read(w.remote("Elsewhere/sub/b.txt")), "beta", "nothing is changed on Drive");

    // and what is moved in is new
    fs::rename(w.remote("Elsewhere/e.txt"), w.remote("Synced/e.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 1, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.local("e.txt")), "not synced");
}

#[test]
fn nothing_is_removed_when_drive_cannot_be_asked_for_sure() {
    let w = World::new("doubt");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/b.txt"), "beta");
    World::put(w.remote("Other/o.txt"), "omega");
    World::put(w.remote("Other/p.txt"), "pi");
    settle(&w);

    // Drive's trash cannot be listed: what was moved there is found by a later sync
    w.cli().trash("/my-files/Docs/a.txt").unwrap();
    w.ctl("fail-trash-list", "");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 0, "{outcome:?} {}", w.log_text());
    assert!(w.local("Docs/a.txt").exists());
    fs::remove_file(w.root.join("ctl/fail-trash-list")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 1, "{outcome:?} {}", w.log_text());
    assert!(w.trashed("a.txt").exists());

    // Drive does not answer for items that are there: "not found" for another one proves nothing
    fs::remove_file(w.remote("Docs/b.txt")).unwrap();
    w.ctl("fail-info", "Docs\nOther\n");
    let outcome = w.run_one();
    assert!(!outcome.ok && outcome.removed == 0 && outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert!(w.local("Docs/b.txt").exists() && uploaded_files(&w).is_empty());
    assert!(w.log_text().contains("Drive does not answer for the id of an item that is there: nothing is removed here in this sync"), "{}", w.log_text());
    w.ctl("fail-info", "");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 1, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.trashed("b.txt")), "beta");

    // Drive has an item whose name cannot be read: it is left alone, and so is everything here
    World::put(w.remote("Other/odd-name.txt"), "odd");
    w.ctl("unreadable", "odd-name.txt\n");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed + outcome.fetched + outcome.held + outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.local("Other/o.txt")), "omega");
    // ... while what Drive deleted in that folder still goes: its id says so, not the listing
    fs::remove_file(w.remote("Other/p.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 1, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.trashed("p.txt")), "pi");
    w.ctl("unreadable", "");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 1, "{outcome:?} {}", w.log_text());

    // a folder cannot be listed: the sync fails, nothing is sent into that folder, and the next sync does it all
    World::tick();
    World::put(w.local("Other/mine.txt"), "mine");
    World::put(w.local("Docs/also-mine.txt"), "also mine");
    w.ctl("fail-list", "Other\n");
    let outcome = w.run_one();
    assert!(!outcome.ok && outcome.errors.iter().any(|e| e.contains("could not look at Other on Drive")), "{outcome:?}");
    assert!(!w.remote("Other/mine.txt").exists(), "{}", w.log_text());
    w.ctl("fail-list", "");
    let outcome = w.run_one();
    assert!(outcome.ok, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.remote("Other/mine.txt")), "mine");
    both(&w);
}

#[test]
fn where_items_cannot_be_found_by_their_id_nothing_is_removed() {
    // from the start: the pair is synced as it was before
    let w = World::new("noids");
    w.ctl("no-uid-paths", "");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/b.txt"), "beta");
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();
    assert!(w.run_one().ok, "{}", w.log_text());
    assert!(w.log_text().contains("does not find items by their id: deletions, renames and moves are not synced"), "{}", w.log_text());
    assert!(!w.state().join("links.json").exists());
    // (tried once a day, not at every sync)
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(calls_since(&w, at), "filesystem size /my-files -j");
    fs::remove_file(w.remote("Docs/a.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 0, "{outcome:?} {}", w.log_text());
    assert!(w.local("Docs/a.txt").exists());

    // ids stop working for a pair whose items are remembered: nothing is concluded from "not found"
    let w = World::new("noids-later");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/b.txt"), "beta");
    World::put(w.remote("Other/o.txt"), "omega");
    settle(&w);
    fs::remove_file(w.remote("Docs/b.txt")).unwrap();
    w.ctl("no-uid-paths", "");
    let outcome = w.run_one();
    assert!(!outcome.ok && outcome.removed == 0 && outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert!(w.local("Docs/a.txt").exists() && w.local("Docs/b.txt").exists() && w.local("Other/o.txt").exists());
    assert!(!w.root.join("trash/files").exists() && uploaded_files(&w).is_empty());
    fs::remove_file(w.root.join("ctl/no-uid-paths")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 1, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.trashed("b.txt")), "beta");
    both(&w);
}

#[test]
fn a_local_folder_that_was_replaced_is_not_taken_for_an_emptied_one() {
    let w = World::new("replaced");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/b.txt"), "beta");
    World::put(w.remote("top.txt"), "top");
    settle(&w);
    let (local, away) = (w.root.join("local"), w.root.join("local-away"));

    // the folder is gone and an empty one is in its place (a disk that is not connected)
    fs::rename(&local, &away).unwrap();
    fs::create_dir(&local).unwrap();
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(!outcome.ok && outcome.errors.iter().any(|e| e.contains("is empty, and it is not the folder that was synced before")), "{outcome:?}");
    assert!(fs::read_dir(&local).unwrap().next().is_none(), "nothing is fetched into it");
    assert_eq!(tree(&w.remote("")).len(), 4, "nothing is changed on Drive");
    let calls = calls_since(&w, at);
    assert!(!calls.contains("filesystem download") && !calls.contains("filesystem upload"), "{calls}");
    // the folder is back: as if nothing had been
    fs::remove_dir(&local).unwrap();
    fs::rename(&away, &local).unwrap();
    quiet_run(&w);

    // A copy of the folder is in its place (brought back from a backup), and
    // a file was deleted on Drive meanwhile. Nothing remembered holds for the
    // copy: nothing is removed, and what is on both sides is not sent again.
    fs::remove_file(w.remote("top.txt")).unwrap();
    fs::rename(&local, &away).unwrap();
    for (rel, text) in tree(&away) {
        match rel.strip_suffix('/') {
            Some(dir) => fs::create_dir_all(local.join(dir)).unwrap(),
            None => World::put(local.join(&rel), &text),
        }
    }
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 0 && outcome.fetched == 0, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("the local folder is not the one that was synced before"), "{}", w.log_text());
    assert_eq!(uploaded_files(&w), ["top.txt"], "only the file Drive does not have is new, as far as can be told");
    both(&w);
}

#[test]
fn folders_that_sync_one_way_or_have_it_switched_off_are_synced_as_before() {
    for (tag, direction, on) in [("up", Direction::UploadOnly, true), ("down", Direction::DownloadOnly, true), ("off", Direction::Both, false)] {
        let mut w = World::new(tag);
        w.config.pairs[0].direction = direction;
        w.config.sync_moves_and_deletions = on;
        World::put(w.remote("Docs/a.txt"), "alpha");
        World::put(w.local("Docs/mine.txt"), "mine");
        assert!(w.run_one().ok, "{}", w.log_text());
        World::tick();
        assert!(w.run_one().ok, "{}", w.log_text());
        let here = w.local("Docs/a.txt").exists();
        fs::remove_file(w.remote("Docs/a.txt")).unwrap();
        w.cli().trash("/my-files/Docs/mine.txt").ok();
        let at = mark(&w);
        let outcome = w.run_one();
        assert!(outcome.ok && outcome.removed + outcome.renamed + outcome.held == 0, "{tag}: {outcome:?} {}", w.log_text());
        assert!(!w.state().join("links.json").exists() && !w.state().join("held.json").exists() && !w.root.join("trash/files").exists(), "{tag}");
        assert_eq!(w.local("Docs/a.txt").exists(), here, "{tag}");
        assert!(w.local("Docs/mine.txt").exists(), "{tag}");
        let calls = calls_since(&w, at);
        assert!(!calls.contains("/trash") && !calls.contains("filesystem rename") && !calls.contains("filesystem move"), "{tag}: {calls}");
        let outcome = w.preview();
        assert!(outcome.ok, "{tag}: {outcome:?}");
    }
}

#[test]
fn switching_it_off_forgets_what_was_remembered_so_nothing_is_removed_because_of_it_later() {
    for (tag, direction, on) in [("offon", Direction::Both, false), ("oneway", Direction::UploadOnly, true)] {
        let mut w = World::new(tag);
        for name in ["a.txt", "b.txt", "c.txt"] {
            World::put(w.remote(&format!("Docs/{name}")), name);
        }
        settle(&w);
        assert!(w.state().join("links.json").exists(), "{tag}");
        World::tick();

        // Switched off (or: the folder syncs one way now). Meanwhile a file
        // is deleted on Drive, and a sync that was fetching another was killed.
        w.config.pairs[0].direction = direction;
        w.config.sync_moves_and_deletions = on;
        fs::remove_file(w.remote("Docs/a.txt")).unwrap();
        World::put(w.remote("Docs/big.bin"), "0123456789");
        World::put(w.local("Docs/big.bin"), "01234");
        fs::write(w.state().join("fetching.json"), r#"["Docs/big.bin","Docs/b.txt"]"#).unwrap();
        fs::write(w.state().join("held-paths"), "Docs/c.txt\n").unwrap();
        let outcome = w.run_one();
        assert!(outcome.ok && outcome.removed + outcome.renamed + outcome.held == 0, "{tag}: {outcome:?} {}", w.log_text());
        for name in ["links.json", "held.json", "held-paths", "held-decision.json", "fetching.json", "look-through-all"] {
            assert!(!w.state().join(name).exists(), "{tag}: {name} is still there");
        }
        assert!(w.log_text().contains("what was remembered for them is forgotten"), "{tag}: {}", w.log_text());
        assert!(w.local("Docs/a.txt").exists() && !w.root.join("trash/files").exists(), "{tag}");
        // the cut-short file was set aside, and is never what Drive has
        assert_eq!(World::read(w.remote("Docs/big.bin")), "0123456789", "{tag}");
        assert_eq!(World::read(w.local("Docs/b.txt")), "b.txt", "{tag}");
        let aside = tree(&w.state().join("quarantine"));
        assert!(aside.iter().any(|(path, text)| path.ends_with("Docs/big.bin") && text == "01234"), "{tag}: {aside:?}");
        // (forgotten once: the next sync says nothing more about it)
        let said = w.log.lock().unwrap().len();
        assert!(w.run_one().ok, "{tag}: {}", w.log_text());
        assert!(!w.log.lock().unwrap()[said..].iter().any(|line| line.contains("forgotten")), "{tag}");

        // Switched on again: every Drive folder is looked through once more,
        // and the file that is here and not on Drive is asked about. It is
        // neither removed nor sent again.
        w.config.pairs[0].direction = Direction::Both;
        w.config.sync_moves_and_deletions = true;
        World::tick();
        let outcome = w.run_one();
        assert!(outcome.ok && outcome.removed == 0 && outcome.held == 1, "{tag}: {outcome:?} {}", w.log_text());
        assert!(w.log_text().contains("looking through every Drive folder once"), "{tag}: {}", w.log_text());
        let held: Vec<String> = links::undecided(&w.state()).into_iter().map(|item| item.path).collect();
        assert_eq!(held, ["Docs/a.txt"], "{tag}");
        assert!(w.local("Docs/a.txt").exists() && !w.remote("Docs/a.txt").exists() && !w.root.join("trash/files").exists(), "{tag}");
        assert_eq!(World::read(w.local("Docs/big.bin")), "0123456789", "{tag}");
        let outcome = w.run_one();
        assert!(outcome.ok && outcome.removed == 0 && outcome.held == 1 && !w.remote("Docs/a.txt").exists(), "{tag}: {outcome:?} {}", w.log_text());
    }
}

#[test]
fn a_file_that_a_killed_sync_was_fetching_is_never_sent_cut_short() {
    let w = World::new("killed");
    World::put(w.remote("Docs/a.txt"), "alpha");
    settle(&w);
    World::tick();
    // Drive has a new file. The sync that fetched it was killed half-way: a
    // part of the file is here, and so is the list of what was being written.
    World::put(w.remote("Docs/big.bin"), "0123456789");
    World::put(w.local("Docs/big.bin"), "01234");
    fs::write(w.state().join("fetching.json"), r#"["Docs/big.bin","Docs/a.txt","../outside.txt"]"#).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 1, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.local("Docs/big.bin")), "0123456789");
    assert_eq!(World::read(w.remote("Docs/big.bin")), "0123456789");
    assert_eq!(World::read(w.local("Docs/a.txt")), "alpha", "a file that is remembered as whole stays");
    assert!(uploaded_files(&w).is_empty() && !w.state().join("fetching.json").exists(), "{:?}", uploaded_files(&w));
    let aside = tree(&w.state().join("quarantine"));
    assert!(aside.iter().any(|(path, text)| path.ends_with("Docs/big.bin") && text == "01234"), "{aside:?}");
    quiet_run(&w);
}

#[test]
fn a_dry_run_tells_what_a_sync_would_do_and_changes_nothing() {
    let w = World::new("dryrun");
    for (rel, text) in MOVES_TREE {
        World::put(w.remote(rel), text);
    }
    World::put(w.remote("Docs/gone.txt"), "gone");
    settle(&w);
    World::tick();

    // on Drive: a file deleted, one renamed, one new. Here: a file renamed, one new, one changed.
    fs::remove_file(w.remote("Docs/gone.txt")).unwrap();
    fs::rename(w.remote("Other/o.txt"), w.remote("Other/o-renamed.txt")).unwrap();
    World::put(w.remote("Docs/new-on-drive.txt"), "n");
    fs::rename(w.local("Folder/x.txt"), w.local("Folder/x-renamed.txt")).unwrap();
    World::put(w.local("Docs/new-here.txt"), "h");
    World::put(w.local("Docs/a.txt"), "alpha, edited");
    engine::forget_seen(&w.state(), "default");
    let state = |w: &World| {
        let mut files = tree(&w.state());
        files.retain(|path, _| path != "lock" && !path.ends_with(".log"));
        files
    };
    let before = (tree(&w.local("")), tree(&w.remote("")), state(&w));
    let at = mark(&w);
    let said = w.log.lock().unwrap().len();
    let outcome = w.preview();
    assert!(outcome.ok, "{outcome:?} {}", w.log_text());
    assert_eq!(before, (tree(&w.local("")), tree(&w.remote("")), state(&w)));
    let calls = calls_since(&w, at);
    for command in ["upload", "download", "rename", "move", "create-folder", "trash", "delete", "restore"] {
        assert!(!calls.contains(&format!("filesystem {command}")), "{command}: {calls}");
    }
    let told = w.log.lock().unwrap()[said..].join("\n");
    for line in [
        "would be renamed on Drive as here: Folder/x.txt -> Folder/x-renamed.txt",
        "rename here as on Drive: Other/o.txt -> Other/o-renamed.txt",
        "fetch from Drive: Docs/new-on-drive.txt",
        "move to the trash (deleted on Drive): Docs/gone.txt (1 file(s), each only if it did not change here)",
        "it would then send 2 file(s) and 0 empty folder(s) to Drive",
    ] {
        assert!(told.contains(line), "{line}: {told}");
    }
    assert!(!told.contains("another name"), "{told}");

    // the sync then does just that
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.renamed == 2 && outcome.removed == 1 && outcome.fetched == 1 && outcome.uploaded == 2, "{outcome:?} {}", w.log_text());
    both(&w);
    quiet_run(&w);
    // ... and a dry run of a pair that is in step says so
    let said = w.log.lock().unwrap().len();
    assert!(w.preview().ok);
    let told = w.log.lock().unwrap()[said..].join("\n");
    assert!(told.contains("nothing to rename, move, remove or fetch") && told.contains("send 0 file(s)"), "{told}");
}

#[test]
fn a_first_look_that_is_cut_short_goes_on_where_it_stopped() {
    let mut w = World::new("resume");
    w.config.parallel_checks = 1;
    for rel in ["A/a.txt", "A/asub/a2.txt", "B/b.txt", "B/bsub/b2.txt", "C/c.txt"] {
        World::put(w.remote(rel), rel);
    }
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();
    let (b, bsub, c) = (w.uid("B"), w.uid("B/bsub"), w.uid("C"));

    // the session ends while the last of the folders is looked at
    w.ctl("logout-at", "asub\n");
    let outcome = w.run_one();
    assert!(!outcome.ok && outcome.auth_expired, "{outcome:?} {}", w.log_text());
    fs::remove_file(w.root.join("ctl/logout-at")).unwrap();

    // the folders that were looked through are passed by
    let at = mark(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.held + outcome.removed + outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    let calls = calls_since(&w, at);
    for uid in [&b, &bsub, &c] {
        assert!(!calls.contains(&format!("filesystem list /my-files/{uid} ")), "{calls}");
    }
    assert!(lists_by_id(&calls) <= 3, "A (it holds a folder that was not looked at) and A/asub: {calls}");
    quiet_run(&w);
}

#[test]
fn what_is_sent_while_drive_renames_the_folder_reaches_the_item_it_belongs_to() {
    let w = World::new("uprace");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Other/o.txt"), "omega");
    settle(&w);
    let a = w.uid("Docs/a.txt");
    World::tick();

    // a changed file and a new one go up, and while they do, the folder gets another name on Drive
    World::put(w.local("Docs/a.txt"), "alpha, edited");
    World::put(w.local("Docs/n.txt"), "new");
    w.ctl("slow", "2");
    let at = mark(&w);
    std::thread::scope(|s| {
        let w = &w;
        s.spawn(move || {
            wait_for_call(w, at, "filesystem upload");
            fs::rename(w.remote("Docs"), w.remote("Moved")).unwrap();
        });
        assert!(w.run_one().ok, "{}", w.log_text());
    });
    fs::remove_file(w.root.join("ctl/slow")).unwrap();
    assert!(w.log_text().contains("renamed or moved on Drive while files were sent to them"), "{}", w.log_text());
    assert_eq!(World::read(w.remote("Moved/a.txt")), "alpha", "the upload made new items at the old place");

    // the next sync gives the folder its new name here, and sends the change to the item it was made to
    let outcome = w.run_one();
    assert!(outcome.ok, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.remote("Moved/a.txt")), "alpha, edited");
    assert_eq!(w.uid("Moved/a.txt"), a);
    assert_eq!(World::read(w.local("Moved/n.txt")), "new");
    let all = both(&w);
    assert_eq!(all["Docs/a.txt"], "alpha, edited", "what the upload made at the old place is a folder of its own: {all:?}");
    no_copies_kept_apart(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    quiet_run(&w);
}

#[test]
fn what_someone_else_adds_while_this_sync_uploads_is_fetched_by_the_next() {
    let w = World::new("lrace");
    World::put(w.remote("Docs/a.txt"), "alpha");
    settle(&w);
    World::tick();

    World::put(w.local("Docs/mine.txt"), "mine");
    w.ctl("slow", "2");
    let at = mark(&w);
    std::thread::scope(|s| {
        let w = &w;
        s.spawn(move || {
            wait_for_call(w, at, "filesystem upload");
            World::put(w.remote("Docs/theirs.txt"), "theirs");
        });
        assert!(w.run_one().ok, "{}", w.log_text());
    });
    fs::remove_file(w.root.join("ctl/slow")).unwrap();
    assert_eq!(World::read(w.remote("Docs/mine.txt")), "mine");
    assert!(!w.local("Docs/theirs.txt").exists());
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 1 && outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    both(&w);
    quiet_run(&w);
}

#[test]
fn a_fetch_that_breaks_off_leaves_no_half_file_and_no_edit_behind() {
    let w = World::new("lbroken");
    World::put(w.remote("Docs/report.txt"), "as on Drive");
    settle(&w);
    World::tick();

    // Drive has a new file; fetching it breaks off half-way, and meanwhile the person edits a file that is on Drive
    World::put(w.remote("Docs/big.bin"), "0123456789");
    w.ctl("fail-download", "big.bin\n");
    w.ctl("slow", "2");
    let at = mark(&w);
    std::thread::scope(|s| {
        let w = &w;
        s.spawn(move || {
            wait_for_call(w, at, "filesystem download");
            World::put(w.local("Docs/report.txt"), "edited meanwhile");
        });
        assert!(!w.run_one().ok);
    });
    fs::remove_file(w.root.join("ctl/slow")).unwrap();
    assert_eq!(World::read(w.local("Docs/report.txt")), "edited meanwhile", "an edit is not a broken download: {}", w.log_text());
    assert!(!w.local("Docs/big.bin").exists(), "the half-written file is set aside: {}", w.log_text());
    assert!(!w.state().join("download-before").exists() && !w.state().join("fetching.json").exists());
    assert!(uploaded_files(&w).is_empty(), "{:?}", uploaded_files(&w));

    // the next sync fetches the file and sends the edit
    w.ctl("fail-download", "");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 1 && outcome.uploaded == 1, "{outcome:?} {}", w.log_text());
    assert_eq!(uploaded_files(&w), ["Docs/report.txt"]);
    both(&w);
    quiet_run(&w);
}

#[test]
fn what_is_changed_here_while_files_are_fetched_goes_up_in_the_same_sync() {
    let w = World::new("lduring");
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Docs/sub/b.txt"), "beta");
    settle(&w);
    World::tick();

    World::put(w.remote("Docs/sub/theirs.txt"), "theirs");
    World::put(w.remote("Docs/sub/also-theirs.txt"), "as it is on Drive");
    w.ctl("slow", "2");
    w.ctl("linger", "2");
    let at = mark(&w);
    std::thread::scope(|s| {
        let w = &w;
        s.spawn(move || {
            wait_for_call(w, at, "filesystem download");
            World::put(w.local("Docs/a.txt"), "alpha, edited meanwhile");
            World::put(w.local("Docs/sub/mine.txt"), "mine");
            fs::create_dir_all(w.local("Docs/made-here")).unwrap();
            // (a file that was just fetched is changed before the download is over)
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !w.local("Docs/sub/also-theirs.txt").exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
            World::put(w.local("Docs/sub/also-theirs.txt"), "changed here right after it came");
        });
        assert!(w.run_one().ok, "{}", w.log_text());
    });
    fs::remove_file(w.root.join("ctl/slow")).unwrap();
    fs::remove_file(w.root.join("ctl/linger")).unwrap();
    assert_eq!(World::read(w.local("Docs/sub/theirs.txt")), "theirs");
    // what the person did is on Drive after that same sync ...
    assert_eq!(World::read(w.remote("Docs/a.txt")), "alpha, edited meanwhile", "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/sub/mine.txt")), "mine", "{}", w.log_text());
    assert_eq!(World::read(w.remote("Docs/sub/also-theirs.txt")), "changed here right after it came", "{}", w.log_text());
    assert!(w.remote("Docs/made-here").is_dir(), "{}", w.log_text());
    // ... and what came from Drive is not sent back
    let sent = uploaded_files(&w);
    assert!(!sent.iter().any(|f| f.ends_with("/theirs.txt") || f.ends_with("b.txt")), "{sent:?}");
    both(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(uploaded_files(&w), sent, "nothing is sent twice");
    quiet_run(&w);
}

/// Every file content that is somewhere: here, on Drive, in the trash here
/// or in Drive's trash.
fn everything(w: &World) -> std::collections::BTreeSet<String> {
    let mut all = std::collections::BTreeSet::new();
    for dir in [w.local(""), w.root.join("remote"), w.root.join("trash/files")] {
        if dir.is_dir() {
            all.extend(tree(&dir).into_iter().filter(|(path, _)| !path.ends_with('/')).map(|(_, text)| text));
        }
    }
    all
}

#[test]
fn an_item_that_drive_replaced_by_another_of_its_name() {
    let w = World::new("replaceditem");
    for (rel, text) in [
        ("Docs/same.txt", "same"),
        ("Docs/other.txt", "old content"),
        ("Docs/edited.txt", "v1"),
        ("Docs/was-file", "a file"),
        ("Docs/was-folder/in.txt", "in the folder"),
        ("Docs/stays.txt", "stays"),
    ] {
        World::put(w.remote(rel), text);
    }
    settle(&w);
    let stays = (ino(w.local("Docs/stays.txt")), w.uid("Docs/stays.txt"));
    World::tick();

    // each is deleted on Drive, and another item gets its name
    fs::remove_file(w.remote("Docs/same.txt")).unwrap();
    World::put(w.remote("Docs/same.txt"), "same");
    fs::remove_file(w.remote("Docs/other.txt")).unwrap();
    World::put(w.remote("Docs/other.txt"), "new content");
    fs::remove_file(w.remote("Docs/edited.txt")).unwrap();
    World::put(w.remote("Docs/edited.txt"), "v2 on Drive");
    World::put(w.local("Docs/edited.txt"), "v2 here");
    fs::remove_file(w.remote("Docs/was-file")).unwrap();
    World::put(w.remote("Docs/was-file/inner.txt"), "inner");
    fs::remove_dir_all(w.remote("Docs/was-folder")).unwrap();
    World::put(w.remote("Docs/was-folder"), "now a file");
    let before = everything(&w);

    let outcome = w.run_one();
    assert!(outcome.ok, "{outcome:?} {}", w.log_text());
    let outcome = w.run_one();
    assert!(outcome.ok, "{outcome:?} {}", w.log_text());
    let all = both(&w);
    assert_eq!(all["Docs/same.txt"], "same");
    assert_eq!(all["Docs/other.txt"], "new content");
    assert_eq!(World::read(w.trashed("other.txt")), "old content");
    assert_eq!(all["Docs/edited.txt"], "v2 on Drive");
    let apart: Vec<(&String, &String)> = all.iter().filter(|(path, _)| path.contains("kept apart")).collect();
    assert!(apart.len() == 1 && apart[0].0.starts_with("Docs/edited (kept apart ") && apart[0].1 == "v2 here", "{apart:?} {}", w.log_text());
    assert_eq!(all["Docs/was-file/inner.txt"], "inner");
    assert_eq!(World::read(w.trashed("was-file")), "a file");
    assert_eq!(all["Docs/was-folder"], "now a file");
    assert_eq!(World::read(w.trashed("was-folder/in.txt")), "in the folder");
    assert_eq!((ino(w.local("Docs/stays.txt")), w.uid("Docs/stays.txt")), stays);
    // nothing that was anywhere is nowhere now
    let after = everything(&w);
    assert!(before.is_subset(&after), "lost: {:?} {}", before.difference(&after).collect::<Vec<_>>(), w.log_text());
    quiet_run(&w);
}

#[test]
fn what_is_never_synced_is_never_touched() {
    let mut w = World::new("neversynced");
    w.config.pairs[0].exclude = vec!["*.iso".to_string(), "cache".to_string()];
    World::put(w.remote("Docs/a.txt"), "alpha");
    World::put(w.remote("Gone/g.txt"), "g");
    World::put(w.remote("Gone/sub/h.txt"), "h");
    World::put(w.remote("Whole/w.txt"), "w");
    let kept = [
        ("Docs/notes.tmp", "tmp"),
        ("Docs/.directory", "[Desktop Entry]"),
        ("Docs/big.iso", "iso"),
        ("cache/c.bin", "c"),
        ("Gone/.~lock.g.txt#", "lock"),
        ("Gone/sub/part.iso", "iso2"),
        ("Whole/.directory", "[Desktop Entry]"),
    ];
    for (rel, text) in kept {
        World::put(w.local(rel), text);
    }
    std::os::unix::fs::symlink("a.txt", w.local("Docs/link")).unwrap();
    settle(&w);
    assert!(!w.state().join("held.json").exists() && uploaded_files(&w).is_empty(), "{:?} {}", uploaded_files(&w), w.log_text());
    quiet_run(&w);

    // Drive gets items with such names: they are not fetched
    World::put(w.remote("Docs/x.tmp"), "x");
    World::put(w.remote("Docs/y.iso"), "y");
    World::put(w.remote("cache/z.txt"), "z");
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched == 0, "{outcome:?} {}", w.log_text());
    assert!(!w.local("Docs/x.tmp").exists() && !w.local("Docs/y.iso").exists() && !w.local("cache/z.txt").exists());

    // Drive deletes the folders and the file: what was synced goes, the rest stays where it is
    w.cli().trash("/my-files/Gone").unwrap();
    w.cli().trash("/my-files/Whole").unwrap();
    fs::remove_file(w.remote("Docs/a.txt")).unwrap();
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.removed == 4 && outcome.held == 0, "{outcome:?} {}", w.log_text());
    for (rel, text) in kept {
        if !rel.starts_with("Whole/") {
            assert_eq!(World::read(w.local(rel)), text, "{rel}");
        }
    }
    assert!(fs::symlink_metadata(w.local("Docs/link")).is_ok());
    assert_eq!(World::read(w.trashed("a.txt")), "alpha");
    assert_eq!(World::read(w.trashed("g.txt")), "g");
    assert_eq!(World::read(w.trashed("h.txt")), "h");
    // (a folder with nothing but its view settings goes as one item, with them)
    assert_eq!(World::read(w.trashed("Whole/w.txt")), "w");
    assert!(!w.local("Whole").exists());
    let in_trash = tree(&w.root.join("trash/files"));
    assert!(in_trash.keys().all(|path| !path.ends_with(".iso") && !path.contains("lock") && !path.ends_with(".tmp")), "{in_trash:?}");
    // none of it ever goes to Drive
    for _ in 0..2 {
        assert!(w.run_one().ok, "{}", w.log_text());
    }
    let there = tree(&w.root.join("remote"));
    assert!(there.keys().all(|path| !path.ends_with("notes.tmp") && !path.ends_with("big.iso") && !path.ends_with("c.bin") && !path.contains("lock") && !path.ends_with("part.iso") && !path.ends_with("link")), "{there:?}");
    assert!(uploaded_files(&w).is_empty(), "{:?}", uploaded_files(&w));
    quiet_run(&w);
}

#[test]
fn changes_on_both_sides_at_once_lose_nothing() {
    let w = World::new("bothsides");
    for rel in ["A/x.txt", "A/y.txt", "B/b.txt", "C/c.txt", "D/d.txt", "D/e.txt", "F/f1.txt", "F/f2.txt", "G/g.txt", "H/h.txt", "H/i.txt"] {
        World::put(w.remote(rel), &format!("content of {rel}"));
    }
    settle(&w);
    World::tick();

    // Drive moves a file into a folder that is renamed here
    fs::rename(w.remote("A/x.txt"), w.remote("B/x.txt")).unwrap();
    fs::rename(w.local("B"), w.local("B2")).unwrap();
    // both sides rename the same folder
    fs::rename(w.remote("C"), w.remote("C-drive")).unwrap();
    fs::rename(w.local("C"), w.local("C-here")).unwrap();
    // Drive renames a file that is changed here
    fs::rename(w.remote("D/d.txt"), w.remote("D/d2.txt")).unwrap();
    World::put(w.local("D/d.txt"), "d, edited here");
    // Drive trashes a folder; here one of its files was moved out of it
    w.cli().trash("/my-files/F").unwrap();
    fs::rename(w.local("F/f1.txt"), w.local("G/f1.txt")).unwrap();
    // a file is deleted on both sides
    fs::remove_file(w.remote("H/h.txt")).unwrap();
    fs::remove_file(w.local("H/h.txt")).unwrap();
    let mut before = everything(&w);
    // (the file that was changed here: its older version is the one thing that is replaced)
    assert!(before.remove("content of D/d.txt"));

    engine::forget_seen(&w.state(), "default");
    for _ in 0..3 {
        let outcome = w.run_one();
        assert!(outcome.ok && outcome.held == 0, "{outcome:?} {}", w.log_text());
    }
    let all = both(&w);
    let after = everything(&w);
    assert!(before.is_subset(&after), "lost: {:?} {}", before.difference(&after).collect::<Vec<_>>(), w.log_text());
    assert_eq!(all["B2/x.txt"], "content of A/x.txt", "{all:?}");
    assert!(!all.contains_key("A/x.txt") && !all.contains_key("B/"), "{all:?}");
    assert_eq!(all["C-drive/c.txt"], "content of C/c.txt", "{all:?}");
    assert!(!all.contains_key("C-here/") && !all.contains_key("C/"), "{all:?}");
    assert_eq!(all["D/d2.txt"], "d, edited here", "{all:?} {}", w.log_text());
    assert!(!all.contains_key("D/d.txt"), "{all:?}");
    assert_eq!(all["G/f1.txt"], "content of F/f1.txt", "{all:?}");
    assert_eq!(World::read(w.trashed("F/f2.txt")), "content of F/f2.txt", "{}", w.log_text());
    assert!(!all.contains_key("F/"), "{all:?}");
    assert!(!all.contains_key("H/h.txt") && all.contains_key("H/i.txt"), "{all:?}");
    no_copies_kept_apart(&w);
    quiet_run(&w);
}

// ---------------------------------------------------------------------------
// Drive's change stream (the events helper tells which items changed)
// ---------------------------------------------------------------------------

use pds_core::events;

impl World {
    /// Names the events helper in the settings (the stand-in plays it too).
    fn with_events(&mut self) {
        self.config.events_path = self.root.join("proton-drive").display().to_string();
    }

    /// What the helper answers from now on when it is asked from a
    /// position: where the stream is, and the items that changed, each as
    /// (kind, the item's id, the id of the folder it is in).
    fn tell(&self, latest: &str, changed: &[(&str, &str, &str)]) {
        let events: Vec<serde_json::Value> =
            changed.iter().map(|(kind, node, parent)| serde_json::json!({"type": kind, "nodeUid": node, "parentNodeUid": parent, "eventId": latest})).collect();
        self.ctl("events", &serde_json::json!({"latestEventId": latest, "events": events}).to_string());
    }

    /// The position in the stream the pair remembers.
    fn position(&self) -> Option<String> {
        events::Position::load(&self.state()).map(|at| at.id)
    }

    /// A run started because something changed (see `events::QUICK_FILE`).
    fn quick_run(&self) -> engine::PairOutcome {
        fs::write(self.state().join(events::QUICK_FILE), "").unwrap();
        self.run_one()
    }
}

/// The Activity list (`recent.json`): each path in the synced folder with what happened to it.
fn shown(w: &World) -> Vec<(String, String)> {
    let top = w.local("");
    pds_core::recent::load(&w.state())
        .into_iter()
        .map(|item| {
            let rel = |path: &Path| path.strip_prefix(&top).unwrap_or(path).to_string_lossy().into_owned();
            let action = format!("{:?}", item.action).to_lowercase();
            let side = if item.uploaded { "to Drive" } else { "from Drive" };
            let was = if item.was.as_os_str().is_empty() { String::new() } else { format!(", was {}", rel(&item.was)) };
            (rel(&item.path), format!("{action} {side}{was}"))
        })
        .collect()
}

/// What a sync asks when nothing changed and the helper says so too.
fn quiet_calls(since: &str) -> Vec<String> {
    let mut calls = vec![
        format!("events list --since {since} -j"),
        "filesystem info /my-files -j".to_string(),
        "filesystem list /trash -j".to_string(),
        "filesystem size /my-files -j".to_string(),
    ];
    calls.sort_unstable();
    calls
}

fn sorted_calls(w: &World, at: usize) -> Vec<String> {
    let calls = calls_since(w, at);
    let mut lines: Vec<String> = calls.lines().map(str::to_string).collect();
    lines.sort_unstable();
    lines
}

/// A settled pair that reads the change stream, after every folder was
/// looked at once more: from here on only what the stream names is.
fn settle_with_events(w: &mut World) {
    settle(w);
    w.with_events();
    // the first sync with the helper only learns where the stream is
    let at = mark(w);
    let outcome = w.run_one();
    assert!(outcome.ok, "{outcome:?} {}", w.log_text());
    assert!(sorted_calls(w, at).contains(&"events list -j".to_string()), "{}", calls_since(w, at));
    assert_eq!(w.position().as_deref(), Some("e0"), "{}", w.log_text());
    assert!(w.log_text().contains("Drive's change stream is read from now on"), "{}", w.log_text());
    // what changed on Drive before that is not told: each folder is looked at once more
    let at = mark(w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert!(lists_by_id(&calls_since(w, at)) >= 1, "{}", calls_since(w, at));
    let at = mark(w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(sorted_calls(w, at), quiet_calls("e0"), "{}", w.log_text());
}

#[test]
fn what_the_change_stream_names_is_looked_at_and_nothing_else() {
    let mut w = World::new("events");
    for (rel, text) in MOVES_TREE {
        World::put(w.remote(rel), text);
    }
    settle_with_events(&mut w);
    let inode: BTreeMap<&str, u64> = MOVES_TREE.iter().map(|(rel, _)| (*rel, ino(w.local(rel)))).collect();
    let (docs, sub, other) = (w.uid("Docs"), w.uid("Docs/sub"), w.uid("Other"));

    // 1: a rename on Drive changes no total. Without the stream it is found within a day; with it, at once
    let a = w.uid("Docs/a.txt");
    fs::rename(w.remote("Docs/a.txt"), w.remote("Docs/a-renamed.txt")).unwrap();
    w.tell("e1", &[("node_updated", &a, &docs)]);
    let at = mark(&w);
    let outcome = w.quick_run();
    assert!(outcome.ok && outcome.renamed == 1 && outcome.fetched + outcome.uploaded + outcome.removed + outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(ino(w.local("Docs/a-renamed.txt")), inode["Docs/a.txt"]);
    // (and the Activity list says so, in place of the line of the file's download)
    let listed = shown(&w);
    assert_eq!(listed[0], ("Docs/a-renamed.txt".to_string(), "renamed from Drive, was Docs/a.txt".to_string()), "{listed:?}");
    assert!(!listed.iter().any(|(path, _)| path == "Docs/a.txt"), "{listed:?}");
    let calls = calls_since(&w, at);
    assert!(calls.contains("events list --since e0 -j"), "{calls}");
    // one folder was listed: the one the item is in
    assert_eq!(lists_by_id(&calls), 1, "{calls}");
    assert!(calls.contains(&format!("filesystem list /my-files/{docs} -j")), "{calls}");
    assert_eq!(w.position().as_deref(), Some("e1"));
    assert!(w.log_text().contains("Drive tells of 1 change(s), in 1 folder(s) here"), "{}", w.log_text());
    both(&w);

    // 2: nothing new: the stream is asked from where it was, and Drive is not looked at
    let at = mark(&w);
    w.tell("e1", &[]);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(sorted_calls(&w, at), quiet_calls("e1"), "{}", w.log_text());

    // 3: a move: the folder the item is in now, and the one it was in, are looked at
    let c = w.uid("Docs/sub/c.txt");
    fs::rename(w.remote("Docs/sub/c.txt"), w.remote("Other/c.txt")).unwrap();
    w.tell("e2", &[("node_updated", &c, &other)]);
    let at = mark(&w);
    let outcome = w.quick_run();
    assert!(outcome.ok && outcome.renamed == 1 && outcome.fetched + outcome.removed + outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(ino(w.local("Other/c.txt")), inode["Docs/sub/c.txt"]);
    assert_eq!(shown(&w)[0], ("Other/c.txt".to_string(), "moved from Drive, was Docs/sub/c.txt".to_string()));
    let calls = calls_since(&w, at);
    assert_eq!(lists_by_id(&calls), 2, "{calls}");
    assert!(calls.contains(&format!("filesystem list /my-files/{sub} -j")) && calls.contains(&format!("filesystem list /my-files/{other} -j")), "{calls}");
    assert_eq!(w.position().as_deref(), Some("e2"));
    both(&w);

    // 4: a new folder with a file in it: the folder it was made in is named; what is in a new folder is looked at with it
    World::put(w.remote("Docs/fresh/n.txt"), "new");
    let (fresh, n) = (w.uid("Docs/fresh"), w.uid("Docs/fresh/n.txt"));
    w.tell("e3", &[("node_created", &fresh, &docs), ("node_created", &n, &fresh)]);
    let at = mark(&w);
    let outcome = w.quick_run();
    assert!(outcome.ok && outcome.fetched == 1 && outcome.renamed + outcome.removed + outcome.held == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(World::read(w.local("Docs/fresh/n.txt")), "new");
    assert_eq!(w.position().as_deref(), Some("e3"));
    // Drive's totals changed with it. A quick run that is told where does not go through the Drive folder for that
    let calls = calls_since(&w, at);
    assert_eq!(lists_by_id(&calls), 2, "{calls}");
    assert!(calls.contains(&format!("filesystem list /my-files/{docs} -j")) && calls.contains(&format!("filesystem list /my-files/{fresh} -j")), "{calls}");
    assert!(!calls.contains("filesystem size /my-files/uid~"), "{calls}");
    // the next regular run compares the totals: it goes into the folders the quick runs worked in, and into no other
    let folder = w.uid("Folder");
    let at = mark(&w);
    w.tell("e3", &[]);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.fetched + outcome.renamed + outcome.removed + outcome.held + outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    let calls = calls_since(&w, at);
    assert!(calls.contains(&format!("filesystem size /my-files/{folder} -j")) && !calls.contains(&format!("filesystem list /my-files/{folder} -j")), "{calls}");
    assert!(calls.contains(&format!("filesystem list /my-files/{docs} -j")), "{calls}");
    // and after it a run with nothing new asks as little as before
    let at = mark(&w);
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(sorted_calls(&w, at), quiet_calls("e3"), "{}", w.log_text());

    // 5: an item put into Drive's trash: its folder is named, and it goes to the trash here
    let o = w.uid("Other/o.txt");
    w.cli().trash("/my-files/Other/o.txt").unwrap();
    w.tell("e4", &[("node_updated", &o, &other)]);
    let outcome = w.quick_run();
    assert!(outcome.ok && outcome.removed == 1, "{outcome:?} {}", w.log_text());
    assert!(!w.local("Other/o.txt").exists() && w.trashed("o.txt").exists(), "{}", w.log_text());
    assert_eq!(shown(&w)[0], ("Other/o.txt".to_string(), "trashed from Drive".to_string()));
    assert_eq!(w.position().as_deref(), Some("e4"));

    // 6: what the stream names outside the synced folder, or twice, costs nothing and breaks nothing
    w.tell("e5", &[("node_updated", "uid~elsewhere==", "uid~nowhere=="), ("node_deleted", "uid~gone==", ""), ("node_updated", &o, &other)]);
    let at = mark(&w);
    let outcome = w.quick_run();
    assert!(outcome.ok && outcome.fetched + outcome.renamed + outcome.removed + outcome.held + outcome.uploaded == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(lists_by_id(&calls_since(&w, at)), 1, "{}", calls_since(&w, at));
    assert_eq!(w.position().as_deref(), Some("e5"));
    both(&w);
}

#[test]
fn the_position_moves_on_only_when_the_named_folders_were_looked_at() {
    let mut w = World::new("eventskeep");
    for (rel, text) in MOVES_TREE {
        World::put(w.remote(rel), text);
    }
    settle_with_events(&mut w);
    let (docs, a) = (w.uid("Docs"), w.uid("Docs/a.txt"));
    fs::rename(w.remote("Docs/a.txt"), w.remote("Docs/a-renamed.txt")).unwrap();
    w.tell("e1", &[("node_updated", &a, &docs)]);

    // the folder cannot be listed: the sync fails, and the stream stays where it was
    w.ctl("fail-list", "Docs\n");
    let outcome = w.quick_run();
    assert!(!outcome.ok && outcome.renamed == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(w.position().as_deref(), Some("e0"), "{}", w.log_text());
    assert!(w.local("Docs/a.txt").exists());

    // a dry run tells what the stream names, and remembers nothing
    w.ctl("fail-list", "");
    let before = w.log_text().len();
    let outcome = w.preview();
    assert!(outcome.ok, "{outcome:?} {}", w.log_text());
    assert!(w.log_text()[before..].contains("a-renamed.txt"), "{}", &w.log_text()[before..]);
    assert_eq!(w.position().as_deref(), Some("e0"));
    assert!(w.local("Docs/a.txt").exists());

    // the next sync is told again
    let at = mark(&w);
    let outcome = w.quick_run();
    assert!(outcome.ok && outcome.renamed == 1, "{outcome:?} {}", w.log_text());
    assert!(calls_since(&w, at).contains("events list --since e0 -j"), "{}", calls_since(&w, at));
    assert_eq!(w.position().as_deref(), Some("e1"));
    both(&w);
}

#[test]
fn when_drive_no_longer_tells_every_folder_is_looked_at_once_more() {
    let mut w = World::new("eventsrefresh");
    for (rel, text) in MOVES_TREE {
        World::put(w.remote(rel), text);
    }
    settle_with_events(&mut w);
    // renamed on Drive while the stream was out of reach
    fs::rename(w.remote("Folder/x.txt"), w.remote("Folder/x2.txt")).unwrap();
    w.ctl("events", &serde_json::json!({"latestEventId": "e9", "refresh": true, "events": []}).to_string());
    let at = mark(&w);
    let outcome = w.quick_run();
    assert!(outcome.ok && outcome.renamed == 0, "{outcome:?} {}", w.log_text());
    assert_eq!(lists_by_id(&calls_since(&w, at)), 0, "a quick run leaves the regular looks to the timer's runs: {}", calls_since(&w, at));
    assert_eq!(w.position().as_deref(), Some("e9"));
    assert!(w.log_text().contains("Drive no longer tells what changed since the last sync"), "{}", w.log_text());
    // the timer's next run looks at the folders again and finds it
    w.tell("e9", &[]);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.renamed == 1, "{outcome:?} {}", w.log_text());
    both(&w);
    let at = mark(&w);
    assert!(w.run_one().ok);
    assert_eq!(sorted_calls(&w, at), quiet_calls("e9"), "{}", w.log_text());
}

#[test]
fn a_helper_that_cannot_answer_changes_nothing() {
    let mut w = World::new("eventsoff");
    for (rel, text) in MOVES_TREE {
        World::put(w.remote(rel), text);
    }
    settle(&w);
    w.with_events();
    // not signed in: the sync goes on as without the helper, and says so
    w.ctl("events-signed-out", "");
    let outcome = w.run_one();
    assert!(outcome.ok, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("the events helper is not signed in"), "{}", w.log_text());
    assert_eq!(w.position(), None);
    fs::remove_file(w.root.join("ctl/events-signed-out")).unwrap();
    // it fails: the same
    w.ctl("events-broken", "");
    let outcome = w.run_one();
    assert!(outcome.ok, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("Drive's change stream could not be read"), "{}", w.log_text());
    assert_eq!(w.position(), None);
    fs::remove_file(w.root.join("ctl/events-broken")).unwrap();
    // it is signed in to another account: its stream is not about this Drive folder
    w.ctl("events", &serde_json::json!({"scope": "other", "latestEventId": "x1", "events": []}).to_string());
    let outcome = w.run_one();
    assert!(outcome.ok, "{outcome:?} {}", w.log_text());
    assert!(w.log_text().contains("does not see this Drive folder"), "{}", w.log_text());
    assert_eq!(w.position(), None);
    // without the helper, what was renamed on Drive is still found by the daily look
    fs::rename(w.remote("Docs/a.txt"), w.remote("Docs/a-renamed.txt")).unwrap();
    age_looks(&w);
    let outcome = w.run_one();
    assert!(outcome.ok && outcome.renamed == 1, "{outcome:?} {}", w.log_text());
    // a file that names no helper is not a setting for one
    w.config.events_path = w.root.join("no-such-program").display().to_string();
    quiet_run(&w);
}

/// The files of the test trash whose name starts with `stem`, with what they hold.
fn in_trash(w: &World, stem: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(w.root.join("trash/files")) else { return Vec::new() };
    entries.flatten().filter(|e| e.file_name().to_string_lossy().starts_with(stem)).map(|e| fs::read_to_string(e.path()).unwrap()).collect()
}

#[test]
fn a_file_edited_on_drive_is_fetched_and_the_older_copy_goes_to_the_trash() {
    let w = World::new("newer-on-drive");
    World::put(w.remote("Notes/todo.txt"), "first");
    World::put(w.remote("Notes/other.txt"), "other");
    // (the second sync remembers which item is which)
    for _ in 0..2 {
        let o = w.run_one();
        assert!(o.ok, "{}", w.log_text());
    }
    assert_eq!(World::read(w.local("Notes/todo.txt")), "first");
    World::tick();

    World::put(w.remote("Notes/todo.txt"), "second, longer, edited on another computer");
    let o = w.run_one();
    assert!(o.ok, "{}", w.log_text());
    assert_eq!(World::read(w.local("Notes/todo.txt")), "second, longer, edited on another computer", "{}", w.log_text());
    assert_eq!(in_trash(&w, "todo"), vec!["first".to_string()], "the older copy is in the trash, not gone");
    assert_eq!(World::read(w.remote("Notes/todo.txt")), "second, longer, edited on another computer", "nothing is sent back");
    assert!(w.log_text().contains("Drive has a newer version of Notes/todo.txt"), "{}", w.log_text());

    // an edit of the same size is found too: by Drive's version, not the size
    World::tick();
    World::put(w.remote("Notes/todo.txt"), "THIRD, longer, edited on another computer");
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(World::read(w.local("Notes/todo.txt")), "THIRD, longer, edited on another computer");

    // and then nothing is left to do
    World::tick();
    let o = w.run_one();
    assert!(o.ok && o.downloaded == 0 && o.uploaded == 0, "{o:?}\n{}", w.log_text());
    assert_eq!(World::read(w.local("Notes/other.txt")), "other");
}

#[test]
fn a_file_changed_on_both_sides_keeps_both() {
    let w = World::new("newer-both-sides");
    World::put(w.remote("Notes/plan.txt"), "first");
    for _ in 0..2 {
        let o = w.run_one();
        assert!(o.ok, "{}", w.log_text());
    }
    World::tick();

    World::put(w.remote("Notes/plan.txt"), "edited on Drive");
    World::put(w.local("Notes/plan.txt"), "edited here");
    let o = w.run_one();
    assert!(o.ok, "{}", w.log_text());
    assert_eq!(World::read(w.local("Notes/plan.txt")), "edited on Drive");
    assert_eq!(World::read(w.remote("Notes/plan.txt")), "edited on Drive", "Drive's edit is not overwritten");
    let kept: Vec<_> = fs::read_dir(w.local("Notes")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains("kept apart")).collect();
    assert_eq!(kept.len(), 1, "{kept:?}\n{}", w.log_text());
    assert_eq!(World::read(w.local(&format!("Notes/{}", kept[0]))), "edited here");
    // (sent to Drive in the same sync or the next)
    if !w.remote(&format!("Notes/{}", kept[0])).exists() {
        assert!(w.run_one().ok, "{}", w.log_text());
    }
    assert_eq!(World::read(w.remote(&format!("Notes/{}", kept[0]))), "edited here");
    assert!(in_trash(&w, "plan").is_empty(), "nothing is thrown away");
}

#[test]
fn a_file_sent_from_here_and_then_edited_on_drive_is_fetched() {
    let w = World::new("newer-after-upload");
    World::put(w.remote("Notes/seed.txt"), "seed");
    for _ in 0..2 {
        let o = w.run_one();
        assert!(o.ok, "{}", w.log_text());
    }
    World::tick();
    World::put(w.local("Notes/mine.txt"), "written here");
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(World::read(w.remote("Notes/mine.txt")), "written here");
    // a sync learns which version of Drive's it is
    World::tick();
    assert!(w.run_one().ok, "{}", w.log_text());
    World::tick();

    World::put(w.remote("Notes/mine.txt"), "then edited on Drive");
    assert!(w.run_one().ok, "{}", w.log_text());
    assert_eq!(World::read(w.local("Notes/mine.txt")), "then edited on Drive");
}
