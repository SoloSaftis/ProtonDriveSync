//! What the sync already knows of a Drive folder, for showing it before
//! Drive answers.
//!
//! A folder pair that syncs both ways remembers every item of its Drive
//! folder ([`Links`]): its name, its id and, for a file that is in step, its
//! size. That is what a listing shows, and reading it takes no request. It is
//! as old as the last sync, so whoever shows it asks Drive as well and puts
//! right what differs; with the folder's id that takes one request however
//! deep the folder lies ([`crate::cli::uid_path`]).

use crate::cli;
use crate::config::Config;
use crate::links::{self, Links};
use crate::paths;

/// One item of a known folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    pub uid: String,
    pub dir: bool,
    /// A file that is in step: its size. Not known for one that waits.
    pub size: Option<u64>,
}

/// A Drive folder as the last sync left it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// The folder's id on Drive.
    pub uid: String,
    pub items: Vec<Item>,
}

/// The names from `root` down to `path` (both remote paths, as the CLI takes
/// them), joined as the links have them; `None` if `path` is not at or below
/// `root`.
fn below(root: &str, path: &str) -> Option<String> {
    let root = root.trim_end_matches('/');
    let mut path = path.trim_end_matches('/').to_string();
    let mut names = Vec::new();
    while path != root {
        let (parent, name) = cli::split_remote(&path)?;
        if !links::valid_name(&name) {
            return None;
        }
        names.push(name);
        path = parent;
    }
    names.reverse();
    Some(names.join("/"))
}

/// The Drive folder `path` as the sync of a folder pair knows it. `None`
/// when no pair that syncs both ways holds it, or when its listing was never
/// looked at (then what is remembered of it may be a part only). Pairs keep
/// links only while renames, moves and deletions are synced.
pub fn folder(config: &Config, path: &str) -> Option<Folder> {
    // (a pair that does not follow changes no longer keeps its links up:
    // what they say may be of long ago)
    config.enabled_pairs().filter(|pair| config.follows_changes(pair)).find_map(|pair| {
        let rel = below(&pair.remote, path)?;
        let links = Links::load(&paths::pair_state_dir(&pair.id))?;
        folder_in(&links, &rel)
    })
}

fn folder_in(links: &Links, rel: &str) -> Option<Folder> {
    let uid = if rel.is_empty() {
        (links.root_seen > 0).then(|| links.root_uid.clone())?
    } else {
        let node = links.get(rel).filter(|node| node.dir && node.seen > 0)?;
        node.uid.clone()
    };
    if uid.is_empty() {
        return None;
    }
    let items = links
        .children(rel)
        // (without an id: a file here that Drive does not have yet)
        .filter(|(_, node)| !node.uid.is_empty())
        .map(|(name, node)| Item {
            name: name.to_string(),
            uid: node.uid.clone(),
            dir: node.dir,
            size: (!node.dir && node.changed != 0).then_some(node.size),
        })
        .collect();
    Some(Folder { uid, items })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::{Local, Node};

    #[test]
    fn the_names_below_a_pairs_drive_folder() {
        assert_eq!(below("/my-files", "/my-files").as_deref(), Some(""));
        assert_eq!(below("/my-files/", "/my-files/Docs/2026/").as_deref(), Some("Docs/2026"));
        assert_eq!(below("/my-files/Work", "/my-files/Work/a b").as_deref(), Some("a b"));
        // another folder, a folder above, another part of Drive
        assert_eq!(below("/my-files/Work", "/my-files/Home"), None);
        assert_eq!(below("/my-files/Work", "/my-files"), None);
        assert_eq!(below("/my-files", "/shared-with-me/x"), None);
        // a name with a slash in it is no local name
        assert_eq!(below("/my-files", "/my-files/a\\/b"), None);
    }

    #[test]
    fn a_folder_is_known_once_its_listing_was_looked_at() {
        let here = Local { size: 7, mtime: 5, changed: 5, ino: 3, ..Local::default() };
        let mut links = Links::new(&[], "root", (1, 1));
        links.insert("Docs", Node::folder("d1", None));
        links.insert("Docs/in-step.txt", Node::file_in_step("f1", &here, 1));
        links.insert("Docs/waits.txt", Node::file_waiting("f2", &here));
        links.insert("Docs/only-here.txt", Node::file_waiting("", &here));
        links.insert("Docs/Sub", Node::folder("d2", None));
        links.insert("Docs/Sub/deep.txt", Node::file_in_step("f3", &here, 1));

        // never looked at: not known, at the top and below
        assert_eq!(folder_in(&links, ""), None);
        assert_eq!(folder_in(&links, "Docs"), None);

        links.root_seen = 10;
        links.set_seen("Docs", 10);
        let top = folder_in(&links, "").unwrap();
        assert_eq!((top.uid.as_str(), top.items.len()), ("root", 1));
        assert_eq!(top.items[0], Item { name: "Docs".into(), uid: "d1".into(), dir: true, size: None });

        let docs = folder_in(&links, "Docs").unwrap();
        assert_eq!(docs.uid, "d1");
        let names: Vec<(&str, Option<u64>)> = docs.items.iter().map(|item| (item.name.as_str(), item.size)).collect();
        // what is directly in it and on Drive; a size only where it is known
        assert_eq!(names, [("Sub", None), ("in-step.txt", Some(7)), ("waits.txt", None)]);

        // a file is no folder, and neither is what is not remembered
        assert_eq!(folder_in(&links, "Docs/in-step.txt"), None);
        assert_eq!(folder_in(&links, "Other"), None);
        assert_eq!(folder_in(&links, "Docs/Sub"), None);
    }
}
