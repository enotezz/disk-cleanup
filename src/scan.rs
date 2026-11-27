use std::collections::HashSet;
use std::ffi::{CString, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Once};
use std::thread::{self, JoinHandle};

use rayon::prelude::*;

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
                let tracked = enter_overlap(&opts);
                let measure = measure_with(&path, &opts, &|child, child_measure| {
                    let _ = tx.send(Outcome::Measured {
                        path: child.to_path_buf(),
                        device,
                        epoch,
                        measure: child_measure,
                    });
                });
                if tracked {
                    leave_overlap(&opts);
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

#[cfg_attr(not(test), allow(dead_code))]
pub fn measure(dir: &Path, opts: &ScanOptions) -> Measure {
    measure_with(dir, opts, &|_, _| {})
}

fn measure_with(dir: &Path, opts: &ScanOptions, report: &(dyn Fn(&Path, Measure) + Sync)) -> Measure {
    ensure_pool();
    if abandoned(opts) {
        return Measure {
            total_bytes: 0,
            partial: true,
        };
    }
    let global = Acc::new();
    let partial = walk_dir(dir, None, &global, &global, opts, true, report);
    Measure {
        total_bytes: global.total.load(Ordering::Acquire),
        partial,
    }
}

fn abandoned(opts: &ScanOptions) -> bool {
    opts.cancel.load(Ordering::Relaxed) || opts.generation.load(Ordering::Relaxed) != opts.epoch
}

fn enter_overlap(opts: &ScanOptions) -> bool {
    let Some(overlap) = &opts.overlap else {
        return false;
    };
    let now = overlap.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
    overlap.peak.fetch_max(now, Ordering::SeqCst);
    let start = std::time::Instant::now();
    while overlap.in_flight.load(Ordering::SeqCst) < overlap.wait_for
        && start.elapsed() < std::time::Duration::from_millis(400)
    {
        thread::sleep(std::time::Duration::from_millis(5));
    }
    true
}

fn leave_overlap(opts: &ScanOptions) {
    if let Some(overlap) = &opts.overlap {
        overlap.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

fn ensure_pool() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(worker_count())
            .build_global();
    });
}

const SHARDS: usize = 32;

struct Acc {
    seen: Vec<Mutex<HashSet<(u64, u64)>>>,
    total: AtomicU64,
}

impl Acc {
    fn new() -> Self {
        let mut seen = Vec::with_capacity(SHARDS);
        for _ in 0..SHARDS {
            seen.push(Mutex::new(HashSet::new()));
        }
        Self {
            seen,
            total: AtomicU64::new(0),
        }
    }

    fn insert(&self, dev: u64, ino: u64) -> bool {
        let shard = (ino as usize) % SHARDS;
        self.seen[shard].lock().expect("inode set").insert((dev, ino))
    }

    fn add(&self, bytes: u64) {
        self.total.fetch_add(bytes, Ordering::AcqRel);
    }
}

fn charge(local: &Acc, global: &Acc, dev: u64, ino: u64, bytes: u64) {
    if std::ptr::eq(local, global) {
        if global.insert(dev, ino) {
            global.add(bytes);
        }
        return;
    }
    if global.insert(dev, ino) {
        global.add(bytes);
    }
    if local.insert(dev, ino) {
        local.add(bytes);
    }
}

#[derive(Clone)]
struct Ent {
    name: OsString,
    dev: u64,
    ino: u64,
    alloc: u64,
    kind: Kind,
}

struct Listing {
    entries: Vec<Ent>,
    partial: bool,
}

fn walk_dir(
    path: &Path,
    known: Option<Ent>,
    local: &Acc,
    global: &Acc,
    opts: &ScanOptions,
    report_children: bool,
    report: &(dyn Fn(&Path, Measure) + Sync),
) -> bool {
    if abandoned(opts) {
        return true;
    }
    let info = match known {
        Some(info) => info,
        None => match stat_ent(path, None) {
            Some(info) => info,
            None => return true,
        },
    };
    let leaf = info.kind != Kind::Directory || info.dev != opts.device;
    charge(local, global, info.dev, info.ino, info.alloc);
    if leaf {
        return false;
    }
    let listing = match list_dir(path) {
        Ok(listing) => listing,
        Err(_) => return true,
    };
    let mut partial = listing.partial;
    let mut subdirs: Vec<(PathBuf, Ent)> = Vec::new();
    for ent in listing.entries {
        if abandoned(opts) {
            partial = true;
            break;
        }
        if ent.name == "." || ent.name == ".." {
            continue;
        }
        let child = path.join(&ent.name);
        if ent.kind != Kind::Directory || ent.dev != opts.device {
            charge(local, global, ent.dev, ent.ino, ent.alloc);
            if report_children && ent.kind == Kind::Directory {
                report(
                    &child,
                    Measure {
                        total_bytes: ent.alloc,
                        partial: false,
                    },
                );
            }
            continue;
        }
        if directory_excluded(&child, &opts.roots, &opts.excludes) {
            continue;
        }
        subdirs.push((child, ent));
    }
    if subdirs.is_empty() {
        return partial;
    }
    let child_partial = AtomicBool::new(partial);
    let parallel = subdirs.len() >= 2;
    let run = |child: &Path, ent: Ent| {
        let tracked = parallel && enter_overlap(opts);
        let was_partial = if report_children {
            let owned = Acc::new();
            let was_partial = walk_dir(child, Some(ent), &owned, global, opts, false, report);
            report(
                child,
                Measure {
                    total_bytes: owned.total.load(Ordering::Acquire),
                    partial: was_partial,
                },
            );
            was_partial
        } else {
            walk_dir(child, Some(ent), local, global, opts, false, report)
        };
        if tracked {
            leave_overlap(opts);
        }
        if was_partial {
            child_partial.store(true, Ordering::Release);
        }
    };
    if parallel {
        subdirs.into_par_iter().for_each(|(child, ent)| run(&child, ent));
    } else if let Some((child, ent)) = subdirs.pop() {
        run(&child, ent);
    }
    child_partial.load(Ordering::Acquire)
}

fn stat_ent(path: &Path, name: Option<OsString>) -> Option<Ent> {
    let meta = fs::symlink_metadata(path).ok()?;
    let file_type = meta.file_type();
    let kind = if file_type.is_symlink() {
        Kind::Symlink
    } else if file_type.is_dir() {
        Kind::Directory
    } else {
        Kind::File
    };
    Some(Ent {
        name: name.unwrap_or_default(),
        dev: meta.dev(),
        ino: meta.ino(),
        alloc: allocated_bytes(&meta),
        kind,
    })
}

fn list_dir(dir: &Path) -> io::Result<Listing> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(listing) = list_dir_bulk(dir) {
            return Ok(listing);
        }
    }
    list_dir_std(dir)
}

fn list_dir_std(dir: &Path) -> io::Result<Listing> {
    let mut entries = Vec::new();
    let mut partial = false;
    for entry in fs::read_dir(dir)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        let path = entry.path();
        match stat_ent(&path, Some(entry.file_name())) {
            Some(ent) => entries.push(ent),
            None => partial = true,
        }
    }
    Ok(Listing { entries, partial })
}

#[cfg(target_os = "macos")]
fn list_dir_bulk(dir: &Path) -> io::Result<Listing> {
    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_DEVID: u32 = 0x0000_0002;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    const ATTR_CMN_FILEID: u32 = 0x0200_0000;
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
    const ATTR_DIR_ALLOCSIZE: u32 = 0x0000_0008;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    let c_path = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul"))?;
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    struct Fd(i32);
    impl Drop for Fd {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let _fd = Fd(fd);
    let mut attrlist = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_DEVID
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_FILEID
            | ATTR_CMN_ERROR,
        volattr: 0,
        dirattr: ATTR_DIR_ALLOCSIZE,
        fileattr: ATTR_FILE_ALLOCSIZE,
        forkattr: 0,
    };
    let mut buf = vec![0u8; 256 * 1024];
    let mut entries = Vec::new();
    let mut partial = false;
    loop {
        let count = unsafe {
            libc::getattrlistbulk(
                fd,
                &mut attrlist as *mut AttrList as *mut libc::c_void,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                0,
            )
        };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        if count == 0 {
            break;
        }
        let mut offset = 0usize;
        for _ in 0..count {
            if offset + 4 > buf.len() {
                partial = true;
                break;
            }
            let entry_len = u32::from_ne_bytes(buf[offset..offset + 4].try_into().unwrap()) as usize;
            if entry_len < 4 || offset + entry_len > buf.len() {
                partial = true;
                break;
            }
            match parse_bulk_entry(&buf[offset..offset + entry_len]) {
                Some((mut ent, sized)) => {
                    if !sized {
                        match stat_ent(&dir.join(&ent.name), Some(ent.name.clone())) {
                            Some(stat) => {
                                ent.dev = stat.dev;
                                ent.ino = stat.ino;
                                ent.alloc = stat.alloc;
                                ent.kind = stat.kind;
                            }
                            None => {
                                partial = true;
                                offset += entry_len;
                                continue;
                            }
                        }
                    }
                    entries.push(ent);
                }
                None => partial = true,
            }
            offset += entry_len;
        }
    }
    Ok(Listing { entries, partial })
}

#[cfg(target_os = "macos")]
fn parse_bulk_entry(entry: &[u8]) -> Option<(Ent, bool)> {
    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_DEVID: u32 = 0x0000_0002;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    const ATTR_CMN_FILEID: u32 = 0x0200_0000;
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;
    const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
    const ATTR_DIR_ALLOCSIZE: u32 = 0x0000_0008;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;

    if entry.len() < 4 + 20 {
        return None;
    }
    let mut offset = 4usize;
    let common = u32::from_ne_bytes(entry.get(offset..offset + 4)?.try_into().ok()?);
    let dirattr = u32::from_ne_bytes(entry.get(offset + 8..offset + 12)?.try_into().ok()?);
    let fileattr = u32::from_ne_bytes(entry.get(offset + 12..offset + 16)?.try_into().ok()?);
    offset += 20;
    let mut name = OsString::new();
    if common & ATTR_CMN_NAME != 0 {
        if offset + 8 > entry.len() {
            return None;
        }
        let data_off = i32::from_ne_bytes(entry[offset..offset + 4].try_into().ok()?);
        let data_len = u32::from_ne_bytes(entry[offset + 4..offset + 8].try_into().ok()?) as usize;
        let start = offset as i32 + data_off;
        if start < 0 {
            return None;
        }
        let start = start as usize;
        let end = start.saturating_add(data_len).min(entry.len());
        let mut bytes = &entry[start..end];
        if bytes.last() == Some(&0) {
            bytes = &bytes[..bytes.len() - 1];
        }
        name = OsString::from_vec(bytes.to_vec());
        offset += 8;
    }
    let mut dev = 0u64;
    if common & ATTR_CMN_DEVID != 0 {
        if offset + 4 > entry.len() {
            return None;
        }
        dev = u32::from_ne_bytes(entry[offset..offset + 4].try_into().ok()?) as u64;
        offset += 4;
    }
    let mut obj_type = 0u32;
    if common & ATTR_CMN_OBJTYPE != 0 {
        if offset + 4 > entry.len() {
            return None;
        }
        obj_type = u32::from_ne_bytes(entry[offset..offset + 4].try_into().ok()?);
        offset += 4;
    }
    let mut ino = 0u64;
    if common & ATTR_CMN_FILEID != 0 {
        if offset + 8 > entry.len() {
            return None;
        }
        ino = u64::from_ne_bytes(entry[offset..offset + 8].try_into().ok()?);
        offset += 8;
    }
    if common & ATTR_CMN_ERROR != 0 {
        if offset + 4 > entry.len() {
            return None;
        }
        let err = u32::from_ne_bytes(entry[offset..offset + 4].try_into().ok()?);
        offset += 4;
        if err != 0 {
            return None;
        }
    }
    let mut alloc = None;
    if dirattr & ATTR_DIR_ALLOCSIZE != 0 {
        if offset + 8 > entry.len() {
            return None;
        }
        let raw = i64::from_ne_bytes(entry[offset..offset + 8].try_into().ok()?);
        offset += 8;
        if raw >= 0 {
            alloc = Some(raw as u64);
        }
    }
    if fileattr & ATTR_FILE_ALLOCSIZE != 0 {
        if offset + 8 > entry.len() {
            return None;
        }
        let raw = i64::from_ne_bytes(entry[offset..offset + 8].try_into().ok()?);
        if raw >= 0 {
            alloc = Some(raw as u64);
        }
    }
    if dev == 0 || ino == 0 || name.is_empty() {
        return None;
    }
    let kind = if obj_type == VLNK {
        Kind::Symlink
    } else if obj_type == VDIR {
        Kind::Directory
    } else {
        Kind::File
    };
    let sized = alloc.is_some();
    Some((
        Ent {
            name,
            dev,
            ino,
            alloc: alloc.unwrap_or(0),
            kind,
        },
        sized,
    ))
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
    use std::sync::{Arc, Mutex};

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
    fn one_walk_reports_each_child_and_counts_a_cross_link_once() {
        let dir = tmp("report");
        let left = dir.join("left");
        let right = dir.join("right");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        let file = left.join("file");
        fs::write(&file, vec![9u8; 64 * 1024]).unwrap();
        fs::hard_link(&file, right.join("file")).unwrap();
        let reports = Mutex::new(Vec::new());
        let options = opts(&dir, device_of(&dir), false);
        let measured = measure_with(&dir, &options, &|path, measure| {
            reports
                .lock()
                .expect("reports")
                .push((path.to_path_buf(), measure));
        });
        assert!(!measured.partial);
        assert_eq!(measured.total_bytes / 1024, du_kb(&dir));
        let reports = reports.lock().expect("reports");
        let left_size = reports.iter().find(|(path, _)| path == &left).expect("left");
        let right_size = reports
            .iter()
            .find(|(path, _)| path == &right)
            .expect("right");
        assert_eq!(left_size.1.total_bytes / 1024, du_kb(&left));
        assert_eq!(right_size.1.total_bytes / 1024, du_kb(&right));
        assert!(left_size.1.total_bytes + right_size.1.total_bytes > measured.total_bytes);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bulk_listing_matches_lstat() {
        let dir = tmp("bulk");
        fs::write(dir.join("file"), vec![8u8; 32 * 1024]).unwrap();
        fs::create_dir(dir.join("empty")).unwrap();
        let listing = list_dir(&dir).unwrap();
        assert!(!listing.partial);
        for ent in &listing.entries {
            let meta = fs::symlink_metadata(dir.join(&ent.name)).unwrap();
            assert_eq!(ent.ino, meta.ino(), "{}", ent.name.to_string_lossy());
            assert_eq!(ent.dev, meta.dev(), "{}", ent.name.to_string_lossy());
            assert_eq!(
                ent.alloc,
                allocated_bytes(&meta),
                "{}",
                ent.name.to_string_lossy()
            );
        }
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
