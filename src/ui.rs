use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::model::App;
use crate::size::format_bytes;

pub struct Row {
    pub name: String,
    pub size: String,
    pub marker: &'static str,
    pub bar: String,
    pub selected: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Up,
    Down,
    Enter,
    Back,
    Quit,
}

pub const FOOTER: &str = "j/k move   enter open   backspace up   q quit";

pub fn view_rows(app: &App) -> Vec<Row> {
    let known: Vec<u64> = app
        .entries()
        .iter()
        .filter(|node| !node.excluded)
        .filter_map(|node| node.measure.as_ref().map(|item| item.total_bytes))
        .collect();
    let max = known.into_iter().max().unwrap_or(0);
    app.entries()
        .iter()
        .enumerate()
        .map(|(index, node)| {
            let (size, marker, bytes) = if node.excluded {
                ("—".to_string(), "excluded", None)
            } else {
                match &node.measure {
                    None => ("…".to_string(), "", None),
                    Some(measure) if measure.partial => {
                        (format_bytes(measure.total_bytes), "partial", Some(measure.total_bytes))
                    }
                    Some(measure) => (format_bytes(measure.total_bytes), "", Some(measure.total_bytes)),
                }
            };
            Row {
                name: node.name.to_string_lossy().into_owned(),
                size,
                marker,
                bar: bytes.map(|value| bar(value, max)).unwrap_or_default(),
                selected: index == app.cursor(),
            }
        })
        .collect()
}

pub fn header_text(app: &App) -> String {
    if app.at_synthetic_root() {
        return "roots".to_string();
    }
    let path = app
        .current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    match app.header() {
        Some(measure) if measure.partial => {
            format!("{path} {} partial", format_bytes(measure.total_bytes))
        }
        Some(measure) => format!("{path} {}", format_bytes(measure.total_bytes)),
        None => format!("{path} …"),
    }
}

pub fn action_from_key(key: KeyEvent) -> Option<Action> {
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return None;
    }
    match key.code {
        KeyCode::Down | KeyCode::Char('j') => Some(Action::Down),
        KeyCode::Up | KeyCode::Char('k') => Some(Action::Up),
        KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => Some(Action::Enter),
        KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => Some(Action::Back),
        KeyCode::Char('q') | KeyCode::Esc => Some(Action::Quit),
        _ => None,
    }
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    if area.height == 0 || area.width == 0 {
        return;
    }
    let width = area.width as usize;
    frame.render_widget(
        Paragraph::new(clip(&header_text(app), width)),
        Rect::new(area.x, area.y, area.width, 1),
    );
    if area.height >= 2 {
        let footer_y = area.y + area.height - 1;
        frame.render_widget(
            Paragraph::new(clip(FOOTER, width)),
            Rect::new(area.x, footer_y, area.width, 1),
        );
    }
    let body_height = area.height.saturating_sub(2) as usize;
    let len = app.entries().len();
    let cursor = app.cursor();
    let start = window_start(app.window_offset(), len, cursor, body_height);
    app.set_window_offset(start);
    let rows = view_rows(app);
    for (offset, row) in rows.iter().skip(start).take(body_height).enumerate() {
        let style = if row.selected {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        let text = clip(
            &format!(
                "{:<40} {:>10} {:<16} {}",
                row.name, row.size, row.bar, row.marker
            ),
            width,
        );
        let y = area.y + 1 + offset as u16;
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(text, style))),
            Rect::new(area.x, y, area.width, 1),
        );
    }
}

fn window_start(scroll: usize, len: usize, cursor: usize, height: usize) -> usize {
    if height == 0 || len == 0 {
        return 0;
    }
    let cursor = cursor.min(len - 1);
    let height = height.min(len);
    let mut scroll = scroll.min(len - height);
    if cursor < scroll {
        scroll = cursor;
    } else if cursor >= scroll + height {
        scroll = cursor + 1 - height;
    }
    scroll
}

fn clip(text: &str, width: usize) -> String {
    text.chars().take(width).collect()
}

fn bar(size: u64, max: u64) -> String {
    if max == 0 {
        return String::new();
    }
    let filled = ((size as u128 * 16) / max as u128).min(16) as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(16 - filled))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::App;
    use crate::scan::{Child, Kind, Measure};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::ffi::OsString;
    use std::path::PathBuf;

    fn child(name: &str, kind: Kind, excluded: bool, own: u64) -> Child {
        Child {
            name: OsString::from(name),
            path: PathBuf::from(format!("/work/{name}")),
            kind,
            excluded,
            own_bytes: own,
        }
    }

    #[test]
    fn pending_directory_has_ellipsis_and_no_bar() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        app.show_children(vec![child("pending", Kind::Directory, false, 0)], Some(1));
        let rows = view_rows(&app);
        assert_eq!(rows[0].size, "…");
        assert_eq!(rows[0].bar, "");
        assert_eq!(rows[0].marker, "");
    }

    #[test]
    fn excluded_directory_has_dash_and_marker() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        app.show_children(vec![child("secrets", Kind::Directory, true, 0)], Some(1));
        let rows = view_rows(&app);
        assert_eq!(rows[0].size, "—");
        assert_eq!(rows[0].marker, "excluded");
        assert_eq!(rows[0].bar, "");
    }

    #[test]
    fn partial_size_uses_format_bytes() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        app.show_children(vec![child("part", Kind::Directory, false, 0)], Some(1));
        app.apply_measure(
            PathBuf::from("/work/part"),
            1,
            Measure {
                total_bytes: 1536,
                partial: true,
            },
        );
        let rows = view_rows(&app);
        assert_eq!(rows[0].size, "1.5KB");
        assert_eq!(rows[0].marker, "partial");
    }

    #[test]
    fn bars_scale_to_the_largest_known_size() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        app.show_children(
            vec![
                child("big", Kind::Directory, false, 0),
                child("half", Kind::Directory, false, 0),
            ],
            Some(1),
        );
        app.apply_measure(
            PathBuf::from("/work/big"),
            1,
            Measure {
                total_bytes: 1024,
                partial: false,
            },
        );
        app.apply_measure(
            PathBuf::from("/work/half"),
            1,
            Measure {
                total_bytes: 512,
                partial: false,
            },
        );
        let rows = view_rows(&app);
        assert_eq!(rows[0].bar, "█".repeat(16));
        assert_eq!(rows[1].bar, format!("{}{}", "█".repeat(8), "░".repeat(8)));
    }

    #[test]
    fn synthetic_header_is_roots() {
        let app = App::new(vec![PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(header_text(&app), "roots");
    }

    #[test]
    fn keys_map_to_actions() {
        assert_eq!(action_from_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)), Some(Action::Down));
        assert_eq!(action_from_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE)), Some(Action::Up));
        assert_eq!(action_from_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), Some(Action::Enter));
        assert_eq!(action_from_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)), Some(Action::Back));
        assert_eq!(action_from_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)), Some(Action::Quit));
        assert_eq!(action_from_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), Some(Action::Quit));
        assert_eq!(action_from_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)), None);
    }

    #[test]
    fn footer_text_matches_the_plan() {
        assert_eq!(FOOTER, "j/k move   enter open   backspace up   q quit");
    }

    #[test]
    fn partial_header_keeps_the_number_and_the_marker() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        app.show_children(Vec::new(), Some(1));
        app.apply_measure(
            PathBuf::from("/work"),
            1,
            Measure {
                total_bytes: 0,
                partial: true,
            },
        );
        let text = header_text(&app);
        assert!(text.contains("0B"), "{text}");
        assert!(text.contains("partial"), "{text}");
    }

    #[test]
    fn cursor_stays_on_screen_and_footer_stays_put() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        let children = (0..20)
            .map(|index| child(&format!("d{index:02}"), Kind::Directory, false, 0))
            .collect();
        app.show_children(children, Some(1));
        app.move_cursor(15);
        let backend = ratatui::backend::TestBackend::new(80, 8);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let line = |y: u16| -> String {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        };
        assert!(line(0).contains("/work"), "{}", line(0));
        assert!(line(7).contains("q quit"), "{}", line(7));
        let body: String = (1..7).map(line).collect();
        assert!(body.contains("d15"), "{body}");
        assert!(!body.contains("d00"), "{body}");
    }

    #[test]
    fn moving_up_inside_the_window_does_not_scroll() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        let children = (0..20)
            .map(|index| child(&format!("d{index:02}"), Kind::Directory, false, 0))
            .collect();
        app.show_children(children, Some(1));
        app.move_cursor(6);
        let body = |app: &mut App| -> String {
            let backend = ratatui::backend::TestBackend::new(80, 8);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|frame| draw(frame, app)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (1..7)
                .map(|y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect()
        };
        let _opened = body(&mut app);
        app.move_cursor(-1);
        let after_up = body(&mut app);
        assert!(after_up.contains("d06"), "{after_up}");
        assert!(!after_up.contains("d00"), "{after_up}");
        for _ in 0..4 {
            app.move_cursor(-1);
            let still = body(&mut app);
            assert!(!still.contains("d00"), "{still}");
            assert!(still.contains("d06"), "{still}");
        }
        app.move_cursor(-1);
        let shifted = body(&mut app);
        assert!(shifted.contains("d00"), "{shifted}");
        assert!(!shifted.contains("d06"), "{shifted}");
    }

    #[test]
    fn a_long_name_does_not_wrap_onto_the_next_row() {
        let mut app = App::new(vec![PathBuf::from("/work")]);
        app.show_children(
            vec![child(&"n".repeat(50), Kind::File, false, 10)],
            Some(1),
        );
        let backend = ratatui::backend::TestBackend::new(20, 4);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let line = |y: u16| -> String {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        };
        let name_rows = (0..4).filter(|y| line(*y).contains("nnn")).count();
        assert_eq!(name_rows, 1, "{:?}", (0..4).map(line).collect::<Vec<_>>());
        assert!(line(3).contains("q quit") || line(3).contains("j/k"), "{}", line(3));
    }
}
