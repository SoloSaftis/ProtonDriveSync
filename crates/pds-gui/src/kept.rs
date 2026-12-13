//! Lists kept from the last time Drive was read, so a page can show them at
//! once while it asks Drive again (reading the photo timeline of a large
//! library takes many seconds, a folder a second or more).
//!
//! They lie in `lists/` in the state folder, readable by the user only, and
//! are forgotten at sign-out: the next account must not see them.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Serialize;

use pds_core::{paths, util};

fn dir() -> PathBuf {
    paths::state_dir().join("lists")
}

fn load_from<T: DeserializeOwned>(dir: &Path, name: &str) -> Option<T> {
    serde_json::from_slice(&fs::read(dir.join(name)).ok()?).ok()
}

fn save_to<T: Serialize>(dir: &Path, name: &str, list: &T) {
    // (a list that cannot be kept is read from Drive next time, as before)
    let Ok(text) = serde_json::to_vec(list) else { return };
    if fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).is_ok() {
        let _ = util::write_atomic(&dir.join(name), &text);
    }
}

/// The list kept under `name`; `None` if there is none that can be read.
pub fn load<T: DeserializeOwned>(name: &str) -> Option<T> {
    load_from(&dir(), name)
}

pub fn save<T: Serialize>(name: &str, list: &T) {
    save_to(&dir(), name, list);
}

/// Forgets every kept list (at sign-out).
pub fn forget_all() {
    let _ = fs::remove_dir_all(dir());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_list_is_kept_for_the_user_only_and_read_back() {
        let top = std::env::temp_dir().join(format!("pds-kept-{}", std::process::id()));
        let _ = fs::remove_dir_all(&top);
        let dir = top.join("lists");
        assert_eq!(load_from::<Vec<String>>(&dir, "a.json"), None);
        save_to(&dir, "a.json", &vec!["x".to_string(), "y".to_string()]);
        assert_eq!(load_from::<Vec<String>>(&dir, "a.json"), Some(vec!["x".to_string(), "y".to_string()]));
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        // what cannot be read as the list asked for is no list
        assert_eq!(load_from::<Vec<u64>>(&dir, "a.json"), None);
        fs::write(dir.join("b.json"), "{ not json").unwrap();
        assert_eq!(load_from::<Vec<String>>(&dir, "b.json"), None);
        let _ = fs::remove_dir_all(&top);
    }
}
