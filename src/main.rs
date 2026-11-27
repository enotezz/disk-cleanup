mod cli;
mod exclude;
mod model;
mod scan;
mod size;
mod ui;

use std::ffi::OsString;
use std::io::{self, stdout};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use cli::Args;
use exclude::directory_excluded;
use model::{App, Nav};
use scan::{
    directory_root, list_children, outcome_applies, spawn, Child, Kind, Measure, Outcome, Request,
    ScanOptions,
};
use ui::{action_from_key, draw, Action};

fn main() {
    let mut args = match Args::try_parse_from(std::env::args_os()) {
        Ok(args) => args,
        Err(err) => {
            let _ = err.print();
            std::process::exit(err.exit_code());
        }
    };
    for root in &mut args.roots {
        if !root.exists() {
            eprintln!("{} does not exist", root.display());
            std::process::exit(1);
        }
        *root = directory_root(root);
    }
    if let Err(err) = browse(args) {
        eprintln!("{err}");
        std::process::exit(1);
    }
}

struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), LeaveAlternateScreen);
    }
}

fn browse(args: Args) -> io::Result<()> {
    enable_raw_mode()?;
    let _restore = Restore;
    execute!(stdout(), EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;

    let cancel = Arc::new(AtomicBool::new(false));
    let generation = Arc::new(AtomicU64::new(0));
    let (req_tx, req_rx) = mpsc::channel();
    let (out_tx, out_rx) = mpsc::channel();
    let worker = spawn(
        ScanOptions {
            excludes: args.excludes.clone(),
            roots: args.roots.clone(),
            device: 0,
            cancel: Arc::clone(&cancel),
            generation: Arc::clone(&generation),
            epoch: 0,
            overlap: None,
        },
        req_rx,
        out_tx,
    );

    let mut app = App::new(args.roots.clone());
    show_current(&mut app, &args, &cancel, &generation, &req_tx);

    loop {
        while let Ok(Outcome::Measured {
            path,
            device,
            epoch,
            measure,
        }) = out_rx.try_recv()
        {
            if outcome_applies(epoch, generation.load(Ordering::Relaxed)) {
                app.apply_measure(path, device, measure);
            }
        }
        terminal.draw(|frame| draw(frame, &mut app))?;
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        match action_from_key(key) {
            Some(Action::Quit) => break,
            Some(Action::Up) => app.move_cursor(-1),
            Some(Action::Down) => app.move_cursor(1),
            Some(Action::Enter) => {
                if let Nav::Into(_) = app.enter() {
                    show_current(&mut app, &args, &cancel, &generation, &req_tx);
                }
            }
            Some(Action::Back) => match app.back() {
                Nav::Up(_) | Nav::UpSynthetic => {
                    show_current(&mut app, &args, &cancel, &generation, &req_tx)
                }
                Nav::Stay | Nav::Into(_) => {}
            },
            None => {}
        }
    }

    stop_worker(&cancel, &req_tx, worker, || {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), LeaveAlternateScreen);
    });
    Ok(())
}

fn stop_worker(
    cancel: &AtomicBool,
    tx: &Sender<Request>,
    worker: std::thread::JoinHandle<()>,
    restore: impl FnOnce(),
) {
    cancel.store(true, Ordering::Relaxed);
    let _ = tx.send(Request::Stop);
    restore();
    let _ = worker.join();
}

fn measure_paths(header: &Path, entries: &[model::Node], header_cached: bool) -> Vec<PathBuf> {
    if !header_cached {
        return vec![header.to_path_buf()];
    }
    entries
        .iter()
        .filter(|node| node.kind == Kind::Directory && !node.excluded && node.measure.is_none())
        .map(|node| node.path.clone())
        .collect()
}

fn show_current(
    app: &mut App,
    args: &Args,
    cancel: &Arc<AtomicBool>,
    generation: &Arc<AtomicU64>,
    tx: &Sender<Request>,
) {
    if app.at_synthetic_root() {
        let children = args
            .roots
            .iter()
            .map(|root| Child {
                name: OsString::from(root.display().to_string()),
                path: root.clone(),
                kind: Kind::Directory,
                excluded: directory_excluded(root, &args.roots, &args.excludes),
                own_bytes: 0,
            })
            .collect();
        app.show_children(children, None);
        let epoch = generation.fetch_add(1, Ordering::Relaxed) + 1;
        for root in &args.roots {
            if directory_excluded(root, &args.roots, &args.excludes) {
                continue;
            }
            enqueue_or_apply(app, root.clone(), device_of(root), epoch, tx);
        }
        return;
    }

    let dir = app.current_dir().expect("open directory").to_path_buf();
    let device = device_of(&dir);
    let epoch = generation.fetch_add(1, Ordering::Relaxed) + 1;
    let options = ScanOptions {
        excludes: args.excludes.clone(),
        roots: args.roots.clone(),
        device,
        cancel: Arc::clone(cancel),
        generation: Arc::clone(generation),
        epoch,
        overlap: None,
    };
    match list_children(&dir, &options) {
        Ok(children) => app.show_children(children, Some(device)),
        Err(_) => {
            app.show_children(Vec::new(), Some(device));
            app.apply_measure(
                dir.clone(),
                device,
                Measure {
                    total_bytes: 0,
                    partial: true,
                },
            );
        }
    }
    let header_cached = app.cached(&dir, device).is_some();
    for path in measure_paths(&dir, app.entries(), header_cached) {
        enqueue_or_apply(app, path, device, epoch, tx);
    }
}

fn enqueue_or_apply(app: &mut App, path: PathBuf, device: u64, epoch: u64, tx: &Sender<Request>) {
    if let Some(measure) = app.cached(&path, device).cloned() {
        app.apply_measure(path, device, measure);
    } else {
        let _ = tx.send(Request::Measure { path, device, epoch });
    }
}

fn device_of(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .map(|meta| meta.dev())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::Node;
    use std::ffi::OsString;
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::Duration;

    fn node(name: &str, path: &str, kind: Kind, excluded: bool) -> Node {
        Node {
            name: OsString::from(name),
            path: PathBuf::from(path),
            kind,
            excluded,
            own_bytes: 0,
            measure: None,
        }
    }

    #[test]
    fn uncached_header_is_one_walk() {
        let header = PathBuf::from("/work");
        let entries = vec![
            node("a", "/work/a", Kind::Directory, false),
            node("note", "/work/note", Kind::File, false),
            node("secrets", "/work/secrets", Kind::Directory, true),
            node("b", "/work/b", Kind::Directory, false),
        ];
        assert_eq!(
            measure_paths(&header, &entries, false),
            vec![header.clone()]
        );
        assert_eq!(
            measure_paths(&header, &entries, true),
            vec![PathBuf::from("/work/a"), PathBuf::from("/work/b")]
        );
    }

    #[test]
    fn terminal_is_restored_before_the_worker_is_joined() {
        let cancel = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel();
        let running = Arc::new(AtomicBool::new(true));
        let release = Arc::new(AtomicBool::new(false));
        let running_worker = Arc::clone(&running);
        let release_worker = Arc::clone(&release);
        let worker = thread::spawn(move || {
            while !release_worker.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            running_worker.store(false, Ordering::SeqCst);
            let _ = rx.recv();
        });
        thread::sleep(Duration::from_millis(20));
        let mut saw_running = false;
        let release_restore = Arc::clone(&release);
        stop_worker(&cancel, &tx, worker, || {
            saw_running = running.load(Ordering::SeqCst);
            release_restore.store(true, Ordering::SeqCst);
        });
        assert!(saw_running);
    }
}
