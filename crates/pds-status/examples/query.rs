//! Prints the state the file manager shows for each synced folder and the
//! items directly in it, from the state files (read only):
//! `cargo run -p pds-status --example query [STATE_DIR]`.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    let state_dir = std::env::args().nth(1).map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".local/state/proton-drive-sync")
    });
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let roots = pds_status::read_roots(&state_dir);
    let scan = pds_status::Scan::run(&roots, now);
    for root in &roots {
        println!("{} (run: {:?}, synced until: {:?})", root.path.display(), root.params.run_state(), root.params.synced_until);
        println!("  .: {:?}", pds_status::query(&roots, Some(&scan), &root.path, now));
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&root.path).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        entries.sort();
        for path in entries {
            let answer = pds_status::query(&roots, Some(&scan), &path, now);
            println!("  {}: {answer:?}", path.file_name().unwrap_or_default().to_string_lossy());
        }
    }
}
