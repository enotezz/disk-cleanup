use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use std::os::unix::fs::MetadataExt;

use crate::exclude::{directory_excluded, Exclude};
use crate::size::allocated_bytes;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Directory,
    File,
    Symlink,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Child {
    pub name: OsString,
    pub path: PathBuf,
    pub kind: Kind,
    pub excluded: bool,
    pub own_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Measure {
    pub total_bytes: u64,
    pub partial: bool,
}

#[derive(Clone)]
pub struct ScanOptions {
    pub excludes: Vec<Exclude>,
    pub roots: Vec<PathBuf>,
    pub device: u64,
    pub cancel: Arc<AtomicBool>,
    pub generation: Arc<AtomicU64>,
    pub epoch: u64,
    pub overlap: Option<Arc<Overlap>>,
}

pub struct Overlap {
    pub in_flight: AtomicUsize,
    pub peak: AtomicUsize,
    pub wait_for: usize,
}

pub fn list_children(dir: &Path, opts: &ScanOptions) -> io::Result<Vec<Child>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let file_type = meta.file_type();
        let kind = if file_type.is_symlink() {
            Kind::Symlink
        } else if file_type.is_dir() {
            Kind::Directory
        } else {
            Kind::File
        };
        let excluded =
            kind == Kind::Directory && directory_excluded(&path, &opts.roots, &opts.excludes);
        out.push(Child {
            name: entry.file_name(),
            path,
            kind,
            excluded,
            own_bytes: allocated_bytes(&meta),
        });
    }
    Ok(out)
}

pub enum Request {
    Measure {
        path: PathBuf,
        device: u64,
        epoch: u64,
    },
    Stop,
}

pub enum Outcome {
    Measured {
        path: PathBuf,
        device: u64,
        epoch: u64,
        measure: Measure,
    },
}

pub fn directory_root(path: &Path) -> PathBuf {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return path.to_path_buf();
    };
    if !meta.file_type().is_symlink() {
        return path.to_path_buf();
    }
    match fs::metadata(path) {
        Ok(followed) if followed.is_dir() => {
            fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        _ => path.to_path_buf(),
    }
}

pub fn outcome_applies(epoch: u64, generation: u64) -> bool {
    epoch == generation
}

fn worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 8)
}

pub fn spawn(opts: ScanOptions, rx: Receiver<Request>, tx: Sender<Outcome>) -> JoinHandle<()> {
    let count = worker_count();
    let mut worker_txs = Vec::with_capacity(count);
    let mut handles = Vec::with_capacity(count);
    for _ in 0..count {
        let (worker_tx, worker_rx) = mpsc::channel();
        worker_txs.push(worker_tx);
        let worker_opts = opts.clone();
        let worker_tx_out = tx.clone();
        handles.push(thread::spawn(move || {
            worker_loop(worker_opts, worker_rx, worker_tx_out)
        }));
    }
    thread::spawn(move || {
        let mut next = 0usize;
        loop {
            let request = match rx.recv() {
                Ok(request) => request,
                Err(_) => {
                    for worker_tx in &worker_txs {
                        let _ = worker_tx.send(Request::Stop);
                    }
                    break;
                }
            };
            match request {
                Request::Stop => {
                    for worker_tx in &worker_txs {
                        let _ = worker_tx.send(Request::Stop);
                    }
                    break;
                }
                Request::Measure { epoch, .. } => {
                    if opts.generation.load(Ordering::Relaxed) != epoch {
                        continue;
                    }
                    let _ = worker_txs[next % count].send(request);
                    next += 1;
                }
            }
        }
        for handle in handles {
            let _ = handle.join();
        }
    })
}

fn worker_loop(opts: ScanOptions, rx: Receiver<Request>, tx: Sender<Outcome>) {
    while let Ok(request) = rx.recv() {
        match request {
            Request::Stop => break,
            Request::Measure { path, device, epoch } => {
                if opts.generation.load(Ordering::Relaxed) != epoch {
                    continue;
                }
                let mut opts = opts.clone();
                opts.device = device;
                opts.epoch = epoch;
                if let Some(overlap) = opts.overlap.clone() {
                    let now = overlap.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    overlap.peak.fetch_max(now, Ordering::SeqCst);
                    let start = std::time::Instant::now();
                    while overlap.in_flight.load(Ordering::SeqCst) < overlap.wait_for
                        && start.elapsed() < std::time::Duration::from_millis(400)
                    {
                        thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
                let measure = measure(&path, &opts);
                if let Some(overlap) = &opts.overlap {
                    overlap.in_flight.fetch_sub(1, Ordering::SeqCst);
                }
                let partial_cancel = opts.cancel.load(Ordering::Relaxed);
                let _ = tx.send(Outcome::Measured {
                    path,
                    device,
                    epoch,
                    measure,
                });
                if partial_cancel {
                    break;
                }
            }
        }
    }
}

pub fn measure(dir: &Path, opts: &ScanOptions) -> Measure {
    let mut seen = HashSet::new();
    measure_inner(dir, opts, &mut seen)
}

fn abandoned(opts: &ScanOptions) -> bool {
    opts.cancel.load(Ordering::Relaxed) || opts.generation.load(Ordering::Relaxed) != opts.epoch
}

fn measure_inner(dir: &Path, opts: &ScanOptions, seen: &mut HashSet<(u64, u64)>) -> Measure {
    if abandoned(opts) {
        return Measure {
            total_bytes: 0,
            partial: true,
        };
    }
    let meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(_) => {
            return Measure {
                total_bytes: 0,
                partial: true,
            };
        }
    };
    let mut total = 0u64;
    if seen.insert((meta.dev(), meta.ino())) {
        total += allocated_bytes(&meta);
    }
    let file_type = meta.file_type();
    if file_type.is_symlink() || !file_type.is_dir() || meta.dev() != opts.device {
        return Measure {
            total_bytes: total,
            partial: false,
        };
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            return Measure {
                total_bytes: total,
                partial: true,
            };
        }
    };
    let mut partial = false;
    for entry in entries {
        if abandoned(opts) {
            partial = true;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        let path = entry.path();
        let child_meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        let child_type = child_meta.file_type();
        if child_type.is_symlink() || !child_type.is_dir() {
            if seen.insert((child_meta.dev(), child_meta.ino())) {
                total += allocated_bytes(&child_meta);
            }
            continue;
        }
        if child_meta.dev() != opts.device {
            if seen.insert((child_meta.dev(), child_meta.ino())) {
                total += allocated_bytes(&child_meta);
            }
            continue;
        }
        if directory_excluded(&path, &opts.roots, &opts.excludes) {
            continue;
        }
        let child = measure_inner(&path, opts, seen);
        total += child.total_bytes;
        partial |= child.partial;
    }
    Measure {
        total_bytes: total,
        partial,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exclude::parse_exclude;
    use crate::size::allocated_bytes;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "disk-cleanup-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn opts(root: &Path, device: u64, cancel: bool) -> ScanOptions {
        ScanOptions {
            excludes: vec![parse_exclude("secrets").unwrap()],
            roots: vec![root.to_path_buf()],
            device,
            cancel: Arc::new(AtomicBool::new(cancel)),
            generation: Arc::new(AtomicU64::new(0)),
            epoch: 0,
            overlap: None,
        }
    }

    fn device_of(path: &Path) -> u64 {
        fs::metadata(path).unwrap().dev()
    }

    fn du_kb(path: &Path) -> u64 {
        let out = Command::new("/usr/bin/du")
            .args(["-sk"])
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    #[test]
    fn measure_matches_du_sk() {
        let dir = tmp("du");
        fs::write(dir.join("file"), b"hello").unwrap();
        fs::create_dir(dir.join("empty")).unwrap();
        let measured = measure(&dir, &opts(&dir, device_of(&dir), false));
        assert!(!measured.partial);
        assert_eq!(measured.total_bytes / 1024, du_kb(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn secrets_directory_is_skipped_and_secrets_file_is_counted() {
        let dir = tmp("secrets");
        fs::create_dir_all(dir.join("nested").join("secrets")).unwrap();
        fs::write(
            dir.join("nested").join("secrets").join("hidden"),
            vec![1u8; 1024 * 1024],
        )
        .unwrap();
        fs::write(dir.join("secrets"), vec![2u8; 1024 * 1024]).unwrap();

        let options = opts(&dir, device_of(&dir), false);
        let children = list_children(&dir, &options).unwrap();
        let secret_dir = children.iter().find(|c| c.name == "nested").unwrap();
        assert_eq!(secret_dir.kind, Kind::Directory);
        let secret_file = children.iter().find(|c| c.name == "secrets").unwrap();
        assert_eq!(secret_file.kind, Kind::File);
        assert!(!secret_file.excluded);

        let nested = list_children(&dir.join("nested"), &options).unwrap();
        let excluded = nested.iter().find(|c| c.name == "secrets").unwrap();
        assert!(excluded.excluded);
        assert_eq!(excluded.kind, Kind::Directory);

        let measured = measure(&dir, &options);
        let hidden = allocated_bytes(&fs::metadata(dir.join("nested").join("secrets").join("hidden")).unwrap());
        let file = allocated_bytes(&fs::metadata(dir.join("secrets")).unwrap());
        let du_bytes = du_kb(&dir) * 1024;
        assert!(measured.total_bytes < du_bytes);
        assert!(measured.total_bytes >= file);
        assert!(du_bytes - measured.total_bytes >= hidden);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn symlink_to_directory_is_not_followed() {
        let dir = tmp("link");
        fs::create_dir(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("file"), vec![3u8; 64 * 1024]).unwrap();
        std::os::unix::fs::symlink("sub", dir.join("link")).unwrap();
        let measured = measure(&dir, &opts(&dir, device_of(&dir), false));
        assert_eq!(measured.total_bytes / 1024, du_kb(&dir));

        let loop_dir = tmp("loop");
        std::os::unix::fs::symlink(".", loop_dir.join("self")).unwrap();
        let finished = measure(&loop_dir, &opts(&loop_dir, device_of(&loop_dir), false));
        assert!(!finished.partial);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&loop_dir).unwrap();
    }

    #[test]
    fn other_device_is_a_leaf() {
        let dir = tmp("dev");
        fs::write(dir.join("file"), vec![4u8; 32 * 1024]).unwrap();
        let wrong = device_of(&dir).wrapping_add(1);
        let measured = measure(&dir, &opts(&dir, wrong, false));
        assert_eq!(
            measured.total_bytes,
            allocated_bytes(&fs::symlink_metadata(&dir).unwrap())
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hard_links_count_once() {
        let dir = tmp("hard");
        let first = dir.join("a");
        fs::write(&first, vec![5u8; 16 * 1024]).unwrap();
        fs::hard_link(&first, dir.join("b")).unwrap();
        let options = opts(&dir, device_of(&dir), false);
        let children = list_children(&dir, &options).unwrap();
        let a = children.iter().find(|c| c.name == "a").unwrap();
        let b = children.iter().find(|c| c.name == "b").unwrap();
        assert_eq!(a.own_bytes + b.own_bytes, a.own_bytes * 2);
        let measured = measure(&dir, &options);
        assert_eq!(measured.total_bytes / 1024, du_kb(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_child_marks_parent_partial() {
        let dir = tmp("locked");
        let child = dir.join("locked");
        fs::create_dir(&child).unwrap();
        fs::write(child.join("file"), vec![6u8; 8 * 1024]).unwrap();
        fs::set_permissions(&child, fs::Permissions::from_mode(0o000)).unwrap();
        let measured = measure(&dir, &opts(&dir, device_of(&dir), false));
        fs::set_permissions(&child, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(measured.partial);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cancel_stops_between_entries() {
        let dir = tmp("cancel");
        let child = dir.join("sub");
        fs::create_dir(&child).unwrap();
        fs::write(child.join("file"), vec![7u8; 64 * 1024]).unwrap();
        let file_bytes = allocated_bytes(&fs::metadata(child.join("file")).unwrap());
        let measured = measure(&dir, &opts(&dir, device_of(&dir), true));
        assert!(measured.partial);
        assert!(measured.total_bytes < file_bytes);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn spawn_measures_one_directory_then_stops() {
        let dir = tmp("worker");
        fs::write(dir.join("file"), b"abc").unwrap();
        let device = device_of(&dir);
        let (req_tx, req_rx) = std::sync::mpsc::channel();
        let (out_tx, out_rx) = std::sync::mpsc::channel();
        let handle = spawn(opts(&dir, device, false), req_rx, out_tx);
        req_tx
            .send(Request::Measure {
                path: dir.clone(),
                device,
                epoch: 0,
            })
            .unwrap();
        match out_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
        {
            Outcome::Measured {
                path,
                device: got,
                epoch,
                measure,
            } => {
                assert_eq!(epoch, 0);
                assert_eq!(path, dir);
                assert_eq!(got, device);
                assert!(!measure.partial);
            }
        }
        req_tx.send(Request::Stop).unwrap();
        handle.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn changed_generation_is_partial_and_skips_the_child() {
        let dir = tmp("gen");
        let child = dir.join("sub");
        fs::create_dir(&child).unwrap();
        fs::write(child.join("file"), vec![9u8; 64 * 1024]).unwrap();
        let file_bytes = allocated_bytes(&fs::metadata(child.join("file")).unwrap());
        let mut options = opts(&dir, device_of(&dir), false);
        options.generation = Arc::new(AtomicU64::new(5));
        options.epoch = 1;
        let measured = measure(&dir, &options);
        assert!(measured.partial);
        assert!(measured.total_bytes < file_bytes);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sibling_directories_are_measured_together() {
        let dir = tmp("parallel");
        let first = dir.join("a");
        let second = dir.join("b");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        fs::write(first.join("file"), b"a").unwrap();
        fs::write(second.join("file"), b"b").unwrap();
        let device = device_of(&dir);
        let overlap = Arc::new(Overlap {
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            wait_for: 2,
        });
        let mut options = opts(&dir, device, false);
        options.overlap = Some(Arc::clone(&overlap));
        let (req_tx, req_rx) = std::sync::mpsc::channel();
        let (out_tx, out_rx) = std::sync::mpsc::channel();
        let handle = spawn(options, req_rx, out_tx);
        for path in [&first, &second] {
            req_tx
                .send(Request::Measure {
                    path: path.clone(),
                    device,
                    epoch: 0,
                })
                .unwrap();
        }
        let mut got = Vec::new();
        while got.len() < 2 {
            match out_rx.recv_timeout(std::time::Duration::from_secs(3)) {
                Ok(Outcome::Measured { path, .. }) => got.push(path),
                Err(err) => panic!("outcomes stopped at {got:?}: {err}"),
            }
        }
        assert!(
            overlap.peak.load(Ordering::SeqCst) >= 2,
            "peak {}",
            overlap.peak.load(Ordering::SeqCst)
        );
        req_tx.send(Request::Stop).unwrap();
        handle.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn spawn_skips_a_stale_epoch() {
        let dir = tmp("epoch");
        fs::write(dir.join("file"), b"abc").unwrap();
        let device = device_of(&dir);
        let mut options = opts(&dir, device, false);
        options.generation = Arc::new(AtomicU64::new(2));
        options.epoch = 2;
        let (req_tx, req_rx) = std::sync::mpsc::channel();
        let (out_tx, out_rx) = std::sync::mpsc::channel();
        let handle = spawn(options, req_rx, out_tx);
        req_tx
            .send(Request::Measure {
                path: dir.join("stale"),
                device,
                epoch: 1,
            })
            .unwrap();
        req_tx
            .send(Request::Measure {
                path: dir.clone(),
                device,
                epoch: 2,
            })
            .unwrap();
        match out_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
        {
            Outcome::Measured { path, epoch, .. } => {
                assert_eq!(path, dir);
                assert_eq!(epoch, 2);
            }
        }
        req_tx.send(Request::Stop).unwrap();
        handle.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn symlink_directory_root_is_the_target() {
        let dir = tmp("linkroot");
        fs::write(dir.join("file"), vec![1u8; 8192]).unwrap();
        let link = std::env::temp_dir().join(format!("disk-cleanup-linkroot-link-{}", std::process::id()));
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert_eq!(directory_root(&link), fs::canonicalize(&dir).unwrap());
        let _ = fs::remove_file(&link);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn outcome_from_an_older_epoch_does_not_apply() {
        assert!(!outcome_applies(1, 2));
        assert!(outcome_applies(2, 2));
    }
}
