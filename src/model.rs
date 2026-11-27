use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::scan::{Child, Kind, Measure};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Nav {
    Stay,
    Into(PathBuf),
    Up(PathBuf),
    UpSynthetic,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub name: OsString,
    pub path: PathBuf,
    pub kind: Kind,
    pub excluded: bool,
    pub own_bytes: u64,
    pub measure: Option<Measure>,
}

pub struct App {
    roots: Vec<PathBuf>,
    stack: Vec<PathBuf>,
    entries: Vec<Node>,
    cursor: usize,
    scroll: usize,
    header: Option<Measure>,
    listing_device: Option<u64>,
    cache: HashMap<(PathBuf, u64), Measure>,
}

impl App {
    pub fn new(roots: Vec<PathBuf>) -> Self {
        let stack = if roots.len() == 1 {
            vec![roots[0].clone()]
        } else {
            Vec::new()
        };
        Self {
            roots,
            stack,
            entries: Vec::new(),
            cursor: 0,
            scroll: 0,
            header: None,
            listing_device: None,
            cache: HashMap::new(),
        }
    }

    pub fn at_synthetic_root(&self) -> bool {
        self.stack.is_empty()
    }

    pub fn current_dir(&self) -> Option<&Path> {
        self.stack.last().map(PathBuf::as_path)
    }

    pub fn entries(&self) -> &[Node] {
        &self.entries
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn window_offset(&self) -> usize {
        self.scroll
    }

    pub fn set_window_offset(&mut self, offset: usize) {
        self.scroll = offset;
    }

    pub fn header(&self) -> Option<&Measure> {
        self.header.as_ref()
    }

    pub fn show_children(&mut self, children: Vec<Child>, listing_device: Option<u64>) {
        self.listing_device = listing_device;
        self.header = None;
        self.cursor = 0;
        self.scroll = 0;
        self.entries = children
            .into_iter()
            .map(|child| {
                let measure = if child.excluded {
                    None
                } else if matches!(child.kind, Kind::File | Kind::Symlink) {
                    Some(Measure {
                        total_bytes: child.own_bytes,
                        partial: false,
                    })
                } else if let Some(device) = listing_device {
                    self.cache.get(&(child.path.clone(), device)).cloned()
                } else {
                    None
                };
                Node {
                    name: child.name,
                    path: child.path,
                    kind: child.kind,
                    excluded: child.excluded,
                    own_bytes: child.own_bytes,
                    measure,
                }
            })
            .collect();
        self.sort_entries();
    }

    pub fn apply_measure(&mut self, path: PathBuf, device: u64, measure: Measure) {
        if !measure.partial {
            self.cache.insert((path.clone(), device), measure.clone());
        }
        let visible = match self.listing_device {
            Some(listing) => device == listing,
            None => true,
        };
        if visible {
            if let Some(node) = self.entries.iter_mut().find(|node| node.path == path) {
                if !node.excluded {
                    node.measure = Some(measure.clone());
                }
            }
        }
        if self.current_dir() == Some(path.as_path()) && self.listing_device == Some(device) {
            self.header = Some(measure);
        }
        let selected = self.entries.get(self.cursor).map(|node| node.path.clone());
        self.sort_entries();
        if let Some(selected) = selected {
            if let Some(index) = self.entries.iter().position(|node| node.path == selected) {
                self.cursor = index;
            }
        }
    }

    pub fn cached(&self, path: &Path, device: u64) -> Option<&Measure> {
        self.cache.get(&(path.to_path_buf(), device))
    }

    pub fn move_cursor(&mut self, delta: isize) {
        if self.entries.is_empty() {
            self.cursor = 0;
            return;
        }
        let last = self.entries.len() as isize - 1;
        let next = (self.cursor as isize + delta).clamp(0, last);
        self.cursor = next as usize;
    }

    pub fn enter(&mut self) -> Nav {
        let Some(node) = self.entries.get(self.cursor) else {
            return Nav::Stay;
        };
        if node.excluded || node.kind != Kind::Directory {
            return Nav::Stay;
        }
        let path = node.path.clone();
        self.stack.push(path.clone());
        Nav::Into(path)
    }

    pub fn back(&mut self) -> Nav {
        if self.stack.is_empty() || (self.stack.len() == 1 && self.roots.len() == 1) {
            return Nav::Stay;
        }
        self.stack.pop();
        match self.stack.last() {
            Some(path) => Nav::Up(path.clone()),
            None => Nav::UpSynthetic,
        }
    }

    fn sort_entries(&mut self) {
        self.entries.sort_by(|left, right| {
            group(left)
                .cmp(&group(right))
                .then_with(|| match group(left) {
                    0 | 3 => right
                        .measure
                        .as_ref()
                        .map(|item| item.total_bytes)
                        .unwrap_or(0)
                        .cmp(
                            &left
                                .measure
                                .as_ref()
                                .map(|item| item.total_bytes)
                                .unwrap_or(0),
                        )
                        .then_with(|| left.name.cmp(&right.name)),
                    _ => left.name.cmp(&right.name),
                })
        });
    }
}

fn group(node: &Node) -> u8 {
    if node.kind == Kind::Directory {
        if node.excluded {
            2
        } else if node.measure.is_some() {
            0
        } else {
            1
        }
    } else {
        3
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Child, Kind, Measure};
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    fn child(name: &str, kind: Kind, excluded: bool, own: u64) -> Child {
        Child {
            name: OsString::from(name),
            path: PathBuf::from(format!("/work/{name}")),
            kind,
            excluded,
            own_bytes: own,
        }
    }

    fn names(app: &App) -> Vec<String> {
        app.entries()
            .iter()
            .map(|node| node.name.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn single_root_back_stays() {
        let app = App::new(vec![PathBuf::from("/work")]);
        assert_eq!(app.current_dir(), Some(PathBuf::from("/work").as_path()));
        assert!(!app.at_synthetic_root());
        let mut app = app;
        assert_eq!(app.back(), Nav::Stay);
    }

    #[test]
    fn two_roots_enter_and_return_to_synthetic() {
        let mut app = App::new(vec![PathBuf::from("/a"), PathBuf::from("/b")]);
        assert!(app.at_synthetic_root());
        assert_eq!(app.current_dir(), None);
        app.show_children(
            vec![
                Child {
                    name: OsString::from("a"),
                    path: PathBuf::from("/a"),
                    kind: Kind::Directory,
                    excluded: false,
                    own_bytes: 0,
                },
                Child {
                    name: OsString::from("b"),
                    path: PathBuf::from("/b"),
                    kind: Kind::Directory,
                    excluded: false,
                    own_bytes: 0,
                },
            ],
            None,
        );
        assert_eq!(app.enter(), Nav::Into(PathBuf::from("/a")));
        assert_eq!(app.back(), Nav::UpSynthetic);
        assert!(app.at_synthetic_root());
    }

    #[test]
    fn sort_groups_known_dirs_then_pending_then_excluded_then_files() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        app.show_children(
            vec![
                child("z-dir", Kind::Directory, false, 0),
                child("m-dir", Kind::Directory, false, 0),
                child("a-dir", Kind::Directory, false, 0),
                child("ex", Kind::Directory, true, 0),
                child("big", Kind::File, false, 30),
                child("small", Kind::File, false, 10),
            ],
            Some(1),
        );
        app.apply_measure(
            PathBuf::from("/work/z-dir"),
            1,
            Measure {
                total_bytes: 10,
                partial: false,
            },
        );
        app.apply_measure(
            PathBuf::from("/work/a-dir"),
            1,
            Measure {
                total_bytes: 10,
                partial: false,
            },
        );
        assert_eq!(
            names(&app),
            vec!["a-dir", "z-dir", "m-dir", "ex", "big", "small"]
        );
    }

    #[test]
    fn cursor_stays_on_path_and_partial_is_not_cached() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        app.show_children(
            vec![
                child("a", Kind::Directory, false, 0),
                child("b", Kind::File, false, 1),
                child("c", Kind::File, false, 50),
            ],
            Some(1),
        );
        app.move_cursor(2);
        assert_eq!(app.entries()[app.cursor()].name, "b");
        app.apply_measure(
            PathBuf::from("/work/a"),
            1,
            Measure {
                total_bytes: 100,
                partial: false,
            },
        );
        assert_eq!(app.entries()[app.cursor()].name, "b");
        app.apply_measure(
            PathBuf::from("/work/b"),
            1,
            Measure {
                total_bytes: 80,
                partial: false,
            },
        );
        assert_eq!(app.entries()[app.cursor()].name, "b");
        assert_eq!(app.cached(Path::new("/work/a"), 1).unwrap().total_bytes, 100);

        app.apply_measure(
            PathBuf::from("/work/a"),
            1,
            Measure {
                total_bytes: 5,
                partial: true,
            },
        );
        assert_eq!(app.cached(Path::new("/work/a"), 1).unwrap().total_bytes, 100);
    }

    #[test]
    fn cache_is_keyed_by_path_and_device() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        let path = PathBuf::from("/work/mount");
        app.apply_measure(
            path.clone(),
            1,
            Measure {
                total_bytes: 10,
                partial: false,
            },
        );
        app.apply_measure(
            path.clone(),
            2,
            Measure {
                total_bytes: 20,
                partial: false,
            },
        );
        assert_eq!(app.cached(&path, 1).unwrap().total_bytes, 10);
        assert_eq!(app.cached(&path, 2).unwrap().total_bytes, 20);
        app.show_children(
            vec![Child {
                name: OsString::from("mount"),
                path: path.clone(),
                kind: Kind::Directory,
                excluded: false,
                own_bytes: 0,
            }],
            Some(1),
        );
        assert_eq!(app.entries()[0].measure.as_ref().unwrap().total_bytes, 10);
    }

    #[test]
    fn enter_on_excluded_stays() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        app.show_children(vec![child("secrets", Kind::Directory, true, 0)], Some(1));
        assert_eq!(app.enter(), Nav::Stay);
    }

    #[test]
    fn header_uses_listing_device_and_empty_cursor_stays() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        app.show_children(vec![], Some(7));
        assert!(app.header().is_none());
        assert_eq!(app.cursor(), 0);
        app.move_cursor(1);
        app.move_cursor(-3);
        assert_eq!(app.cursor(), 0);
        app.apply_measure(
            PathBuf::from("/work"),
            9,
            Measure {
                total_bytes: 3,
                partial: false,
            },
        );
        assert!(app.header().is_none());
        app.apply_measure(
            PathBuf::from("/work"),
            7,
            Measure {
                total_bytes: 4,
                partial: false,
            },
        );
        assert_eq!(app.header().unwrap().total_bytes, 4);
    }
}
