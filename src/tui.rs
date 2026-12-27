use std::io;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use url::Url;

use crate::enrich::fetch_single_markdown;
use crate::orchestrator::Metasearch;
use crate::privacy::verify_public_url_dns_with;
use crate::types::{Category, SearchQuery, SearchResponse, TimeRange};

const CATEGORIES: &[Category] = &[
    Category::General,
    Category::News,
    Category::Images,
    Category::Tech,
    Category::Code,
    Category::Reference,
];

enum Mode {
    Editing,
    Browsing,
    Reading,
}

struct TuiApp {
    input: String,
    cat_idx: usize,
    mode: Mode,
    response: Option<Arc<SearchResponse>>,
    list_state: ListState,
    status: String,
    reader_title: String,
    reader_text: String,
    reader_scroll: u16,
}

impl TuiApp {
    fn new(initial_query: Option<String>, category: Category) -> Self {
        let cat_idx = CATEGORIES
            .iter()
            .position(|&c| c == category)
            .unwrap_or(0);
        let input = initial_query.unwrap_or_default();
        let mode = if input.is_empty() {
            Mode::Editing
        } else {
            Mode::Browsing
        };
        Self {
            input,
            cat_idx,
            mode,
            response: None,
            list_state: ListState::default(),
            status: "Type a query and press Enter".to_string(),
            reader_title: String::new(),
            reader_text: String::new(),
            reader_scroll: 0,
        }
    }

    fn category(&self) -> Category {
        CATEGORIES[self.cat_idx]
    }

    fn selected_hit(&self) -> Option<&crate::types::FusedHit> {
        let idx = self.list_state.selected()?;
        self.response.as_ref()?.hits.get(idx)
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self
            .response
            .as_ref()
            .map(|r| r.hits.len())
            .unwrap_or(0);
        if len == 0 {
            self.list_state.select(None);
            return;
        }
        let cur = self.list_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, len as isize - 1) as usize;
        self.list_state.select(Some(next));
    }
}

pub async fn run_tui(
    ms: Arc<Metasearch>,
    initial_query: Option<String>,
    category: Category,
    enrich_timeout: Duration,
) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = TuiApp::new(initial_query, category);
    let run_res = run_event_loop(&mut terminal, &mut app, &ms, enrich_timeout).await;

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    run_res
}

async fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut TuiApp,
    ms: &Metasearch,
    enrich_timeout: Duration,
) -> Result<()> {
    if !app.input.is_empty() {
        execute_search(terminal, app, ms).await?;
    }

    loop {
        terminal.draw(|f| draw_ui(f, app))?;

        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            break;
        }

        match app.mode {
            Mode::Editing => match key.code {
                KeyCode::Enter => {
                    execute_search(terminal, app, ms).await?;
                }
                KeyCode::Esc => {
                    app.mode = Mode::Browsing;
                }
                KeyCode::Tab => {
                    app.cat_idx = (app.cat_idx + 1) % CATEGORIES.len();
                }
                KeyCode::BackTab => {
                    app.cat_idx = (app.cat_idx + CATEGORIES.len() - 1) % CATEGORIES.len();
                }
                KeyCode::Backspace => {
                    app.input.pop();
                }
                KeyCode::Char(c) => {
                    app.input.push(c);
                }
                _ => {}
            },
            Mode::Browsing => match key.code {
                KeyCode::Char('q') => break,
                KeyCode::Char('/') => {
                    app.mode = Mode::Editing;
                }
                KeyCode::Tab => {
                    app.cat_idx = (app.cat_idx + 1) % CATEGORIES.len();
                    if !app.input.trim().is_empty() {
                        execute_search(terminal, app, ms).await?;
                    }
                }
                KeyCode::BackTab => {
                    app.cat_idx = (app.cat_idx + CATEGORIES.len() - 1) % CATEGORIES.len();
                    if !app.input.trim().is_empty() {
                        execute_search(terminal, app, ms).await?;
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                KeyCode::Char('r') | KeyCode::Enter => {
                    if let Some(hit) = app.selected_hit().cloned() {
                        app.status = format!("Fetching Markdown via crwlr: {} ...", hit.url);
                        terminal.draw(|f| draw_ui(f, app))?;
                        if let Ok(url) = Url::parse(&hit.url)
                            && verify_public_url_dns_with(&url, ms.doh_resolver().map(Arc::as_ref)).await
                        {
                            match fetch_single_markdown(ms.fetcher(), &url, enrich_timeout).await {
                                Some(md) => {
                                    app.reader_title = hit.title;
                                    app.reader_text = md;
                                    app.reader_scroll = 0;
                                    app.mode = Mode::Reading;
                                    app.status =
                                        "Reader mode — [j/k/PgDn/PgUp] scroll | [Esc/q] back"
                                            .to_string();
                                }
                                None => {
                                    app.status = format!("Could not extract Markdown from {}", hit.url);
                                }
                            }
                        } else {
                            app.status = "Blocked: non-public URL".to_string();
                        }
                    }
                }
                KeyCode::Char('o') => {
                    if let Some(hit) = app.selected_hit() {
                        open_in_browser(&hit.url);
                        app.status = format!("Opened {}", hit.url);
                    }
                }
                _ => {}
            },
            Mode::Reading => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.mode = Mode::Browsing;
                    app.status = "Returned to results".to_string();
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    app.reader_scroll = app.reader_scroll.saturating_add(1);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    app.reader_scroll = app.reader_scroll.saturating_sub(1);
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    app.reader_scroll = app.reader_scroll.saturating_add(12);
                }
                KeyCode::PageUp => {
                    app.reader_scroll = app.reader_scroll.saturating_sub(12);
                }
                _ => {}
            },
        }
    }

    Ok(())
}

async fn execute_search(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut TuiApp,
    ms: &Metasearch,
) -> Result<()> {
    if app.input.trim().is_empty() {
        return Ok(());
    }
    app.status = format!("Searching [{}] '{}' ...", app.category(), app.input);
    terminal.draw(|f| draw_ui(f, app))?;

    let q = SearchQuery {
        text: app.input.clone(),
        category: app.category(),
        time_range: TimeRange::Any,
        page: 1,
        limit: 25,
        engines: None,
        fetch_top: 0,
    };
    let resp = ms.search(&q).await;
    app.status = format!(
        "{} results in {}ms{}",
        resp.hits.len(),
        resp.elapsed_ms,
        if resp.early_cutoff {
            " (early cutoff)"
        } else {
            ""
        }
    );
    app.list_state
        .select(if resp.hits.is_empty() { None } else { Some(0) });
    app.response = Some(resp);
    app.mode = Mode::Browsing;
    Ok(())
}

fn draw_ui(f: &mut ratatui::Frame<'_>, app: &mut TuiApp) {
    let has_instant = app
        .response
        .as_ref()
        .and_then(|r| r.instant_answer.as_ref())
        .is_some();

    let constraints = if has_instant && !matches!(app.mode, Mode::Reading) {
        vec![
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(2),
        ]
    } else {
        vec![Constraint::Length(3), Constraint::Min(5), Constraint::Length(2)]
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(f.area());

    // Search bar
    let search_border = if matches!(app.mode, Mode::Editing) {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let title = format!(" srch [{}] ", app.category());
    let input_widget = Paragraph::new(app.input.as_str()).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(search_border)
            .title(title),
    );
    f.render_widget(input_widget, chunks[0]);

    let (main_area, footer_area) = if has_instant && !matches!(app.mode, Mode::Reading) {
        if let Some(ans) = app
            .response
            .as_ref()
            .and_then(|r| r.instant_answer.as_ref())
        {
            let p = Paragraph::new(format!("{} = {}", ans.title, ans.value)).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Green))
                    .title(format!(" {} ", ans.kind)),
            );
            f.render_widget(p, chunks[1]);
        }
        (chunks[2], chunks[3])
    } else {
        (chunks[1], chunks[2])
    };

    match app.mode {
        Mode::Reading => {
            let reader = Paragraph::new(app.reader_text.as_str())
                .wrap(Wrap { trim: false })
                .scroll((app.reader_scroll, 0))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(format!(" {} ", app.reader_title)),
                );
            f.render_widget(reader, main_area);
        }
        _ => {
            let items: Vec<ListItem> = app
                .response
                .as_ref()
                .map(|resp| {
                    resp.hits
                        .iter()
                        .enumerate()
                        .map(|(i, hit)| {
                            let line1 = Line::from(vec![
                                Span::styled(
                                    format!("{}. {} ", i + 1, hit.title),
                                    Style::default().add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(
                                    format!("[{}]", hit.engines.join(",")),
                                    Style::default().fg(Color::Cyan),
                                ),
                            ]);
                            let line2 = Line::from(Span::styled(
                                format!("   {}", hit.url),
                                Style::default().fg(Color::DarkGray),
                            ));
                            let mut lines = vec![line1, line2];
                            if !hit.snippet.is_empty() {
                                let snip: String = hit.snippet.chars().take(120).collect();
                                lines.push(Line::from(format!("   {snip}")));
                            }
                            ListItem::new(lines)
                        })
                        .collect()
                })
                .unwrap_or_default();

            let list = List::new(items)
                .block(Block::default().borders(Borders::ALL).title(" Results "))
                .highlight_style(
                    Style::default()
                        .bg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                );
            f.render_stateful_widget(list, main_area, &mut app.list_state);
        }
    }

    let help = match app.mode {
        Mode::Editing => "[Enter] search | [Tab] category | [Esc] browse | [Ctrl-C] quit",
        Mode::Browsing => "[/] search | [Tab] category | [j/k] move | [r/Enter] read md | [o] open | [q] quit",
        Mode::Reading => "[j/k/Space/PgUp] scroll | [Esc/q] back to results",
    };
    let footer = Paragraph::new(vec![
        Line::from(Span::styled(app.status.as_str(), Style::default().fg(Color::Cyan))),
        Line::from(Span::styled(help, Style::default().fg(Color::DarkGray))),
    ]);
    f.render_widget(footer, footer_area);
}

fn open_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", url])
        .spawn();
}
