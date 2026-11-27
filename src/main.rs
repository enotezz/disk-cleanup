mod cli;
mod exclude;
mod model;
mod scan;
mod size;
mod ui;

use std::ffi::OsString;
use std::io::{self, stdout};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
use scan::{list_children, spawn, Child, Kind, Measure, Outcome, Request, ScanOptions};
use ui::{action_from_key, draw, Action};

fn main() {
    let args = match Args::try_parse_from(std::env::args_os()) {
        Ok(args) => args,
        Err(err) => {
            let _ = err.print();
            std::process::exit(err.exit_code());
        }
    };
    for root in &args.roots {
        if !root.exists() {
            eprintln!("{} does not exist", root.display());
            std::process::exit(1);
        }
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
    let (req_tx, req_rx) = mpsc::channel();
    let (out_tx, out_rx) = mpsc::channel();
    let worker = spawn(
        ScanOptions {
            excludes: args.excludes.clone(),
            roots: args.roots.clone(),
            device: 0,
            cancel: Arc::clone(&cancel),
        },
        req_rx,
        out_tx,
    );

    let mut app = App::new(args.roots.clone());
    show_current(&mut app, &args, &cancel, &req_tx);

    loop {
        while let Ok(Outcome::Measured {
            path,
            device,
            measure,
        }) = out_rx.try_recv()
        {
            app.apply_measure(path, device, measure);
        }
        terminal.draw(|frame| draw(frame, &app))?;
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
                    show_current(&mut app, &args, &cancel, &req_tx);
                }
            }
            Some(Action::Back) => match app.back() {
                Nav::Up(_) | Nav::UpSynthetic => show_current(&mut app, &args, &cancel, &req_tx),
                Nav::Stay | Nav::Into(_) => {}
            },
            None => {}
        }
    }

    cancel.store(true, Ordering::Relaxed);
    let _ = req_tx.send(Request::Stop);
    let _ = worker.join();
    Ok(())
}

fn show_current(app: &mut App, args: &Args, cancel: &Arc<AtomicBool>, tx: &Sender<Request>) {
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
        for root in &args.roots {
            if directory_excluded(root, &args.roots, &args.excludes) {
                continue;
            }
            enqueue_or_apply(app, root.clone(), device_of(root), tx);
        }
        return;
    }

    let dir = app.current_dir().expect("open directory").to_path_buf();
    let device = device_of(&dir);
    let options = ScanOptions {
        excludes: args.excludes.clone(),
        roots: args.roots.clone(),
        device,
        cancel: Arc::clone(cancel),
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
    enqueue_or_apply(app, dir, device, tx);
    let pending: Vec<PathBuf> = app
        .entries()
        .iter()
        .filter(|node| node.kind == Kind::Directory && !node.excluded && node.measure.is_none())
        .map(|node| node.path.clone())
        .collect();
    for path in pending {
        let _ = tx.send(Request::Measure { path, device });
    }
}

fn enqueue_or_apply(app: &mut App, path: PathBuf, device: u64, tx: &Sender<Request>) {
    if let Some(measure) = app.cached(&path, device).cloned() {
        app.apply_measure(path, device, measure);
    } else {
        let _ = tx.send(Request::Measure { path, device });
    }
}

fn device_of(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .map(|meta| meta.dev())
        .unwrap_or(0)
}
