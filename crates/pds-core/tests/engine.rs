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
        for dir in ["remote/my-files", "ctl", "state", "local"] {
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
    // changed on Drive only: not pulled over the existing local copy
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
    assert_eq!(World::read(w.local("Docs/keep.txt")), "remote keep", "existing local files are never overwritten");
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
    let w = World::new("sent");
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
    let w = World::new("race");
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
    let w = World::new("edited");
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
    let w = World::new("both");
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
    let w = World::new("fresh");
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
    let w = World::new("manynew");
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
    let w = World::new("during");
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
    let w = World::new("fetched");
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
    let w = World::new("unsorted");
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
