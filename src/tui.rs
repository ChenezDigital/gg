//! Full-screen two-column dashboard. Actions run in the normal terminal, then the dashboard resumes.

use std::io::{self, Write};
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::{cursor, execute, terminal};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, HighlightSpacing, List, ListItem, ListState, Padding, Paragraph, Wrap};

use crate::commands::{self, RemoteState};
use crate::config::Config;
use crate::form::{self, Fields};
use crate::interactive::{self, Action};
use crate::update::{self, Version};
use crate::{git, ui};

// Bright variants on purpose: Windows PowerShell 5.1 remaps the console's DarkMagenta slot to its
// blue background and DarkYellow to near-white, which made the plain colors invisible or wrong.
const PALETTE: [Color; 6] = [
    Color::LightGreen,
    Color::LightMagenta,
    Color::LightYellow,
    Color::LightBlue,
    Color::LightCyan,
    Color::LightRed,
];
const ACCENT: Color = Color::Cyan;

enum Entry {
    Header(&'static str),
    Item {
        key: char,
        label: &'static str,
        desc: &'static str,
        action: Action,
    },
}

const fn item(key: char, label: &'static str, desc: &'static str, action: Action) -> Entry {
    Entry::Item {
        key,
        label,
        desc,
        action,
    }
}

const GIT: &[Entry] = &[
    Entry::Header("Changes"),
    item(
        's',
        "Status",
        "Show the working tree status (git status).",
        Action::Status,
    ),
    item(
        'c',
        "Commit",
        "Stage everything and commit with a message.",
        Action::Commit,
    ),
    item(
        'u',
        "Pull",
        "Pull from the upstream branch (fixes remotes first).",
        Action::Pull,
    ),
    item(
        'p',
        "Push",
        "Push the current branch (fixes remotes first, sets upstream if needed).",
        Action::Push,
    ),
    Entry::Header("History"),
    item(
        'b',
        "Branch",
        "Switch to an existing branch or create a new one.",
        Action::Branch,
    ),
    item('g', "Log", "Show the last 25 commits as a graph.", Action::Log),
    Entry::Header("Remotes"),
    item(
        'a',
        "Add remote",
        "Add a remote; owner/repo is expanded to the profile's SSH alias.",
        Action::RemoteAdd,
    ),
    item(
        'e',
        "Edit remote",
        "Change a remote URL (rewritten for the repository profile).",
        Action::RemoteEdit,
    ),
    item(
        'x',
        "Delete remote",
        "Remove a remote from this repository.",
        Action::RemoteDelete,
    ),
    Entry::Header("Identity"),
    item(
        'r',
        "Use profile here",
        "Set commit identity and SSH account for this repository.",
        Action::UseHere,
    ),
];

const ACCOUNTS: &[Entry] = &[
    Entry::Header("Overview"),
    item(
        'w',
        "Who am I",
        "Show identity, remotes and profiles in detail.",
        Action::Whoami,
    ),
    item(
        'o',
        "Clone",
        "Clone owner/repo or a URL with a chosen profile.",
        Action::Clone,
    ),
    item(
        'f',
        "Default profile",
        "Choose the profile used for new clones.",
        Action::Default,
    ),
    Entry::Header("Profiles"),
    item('n', "Add profile", "Create a new account profile.", Action::ProfileAdd),
    item(
        'm',
        "Edit profile",
        "Change name, email, username or SSH settings of a profile.",
        Action::ProfileEdit,
    ),
    item(
        'd',
        "Remove profile",
        "Delete a profile (SSH keys are kept).",
        Action::ProfileRemove,
    ),
    Entry::Header("SSH"),
    item(
        't',
        "Test",
        "Check which GitHub account each SSH key authenticates as.",
        Action::SshTest,
    ),
    item(
        'k',
        "Generate key",
        "Create an ed25519 key for a profile.",
        Action::SshKeygen,
    ),
    item(
        'v',
        "Public key",
        "Print a profile's public key to paste into GitHub.",
        Action::SshPubkey,
    ),
    Entry::Header("Other"),
    item(
        'i',
        "Setup wizard",
        "Detect SSH hosts and create profiles step by step.",
        Action::Setup,
    ),
    item(
        'l',
        "Update gg",
        "Download and install the latest release of gg (gg self-update), checking its checksum first.",
        Action::Update,
    ),
    item('q', "Quit", "Leave gg.", Action::Quit),
];

// The left column when not inside a repository: how to get one.
const CREATE: &[Entry] = &[
    Entry::Header("New repository"),
    item(
        'i',
        "Init",
        "Create a new repository here (and, with gh, on GitHub too).",
        Action::Init,
    ),
    item(
        'o',
        "Clone",
        "Clone owner/repo or a URL with a chosen profile.",
        Action::Clone,
    ),
];

struct RepoInfo {
    name: String,
    branch: String,
    ahead_behind: Option<(u32, u32)>,
    dirty: usize,
    profile: Option<String>,
    author: String,
    remotes: Vec<(String, String, RemoteState)>,
}

impl RepoInfo {
    fn load(cfg: &Config) -> Option<Self> {
        let root = git::repo_root(None)?;
        let name = root.rsplit('/').next().unwrap_or(&root).to_string();
        let branch = git::get(None, &["branch", "--show-current"])
            .or_else(|| git::get(None, &["rev-parse", "--short", "HEAD"]).map(|h| format!("detached {h}")))
            .unwrap_or_else(|| "no commits".into());
        let ahead_behind = git::get(None, &["rev-list", "--left-right", "--count", "@{u}...HEAD"]).and_then(|s| {
            let mut it = s.split_whitespace().filter_map(|n| n.parse().ok());
            let behind = it.next()?;
            Some((it.next()?, behind))
        });
        let dirty = git::get(None, &["status", "--porcelain"])
            .map(|s| s.lines().count())
            .unwrap_or(0);
        let author = match (
            git::get(None, &["config", "user.name"]),
            git::get(None, &["config", "user.email"]),
        ) {
            (Some(n), Some(e)) => format!("{n} <{e}>"),
            (n, e) => n.or(e).unwrap_or_else(|| "no author configured".into()),
        };
        let remotes = git::remotes(None)
            .into_iter()
            .map(|r| {
                let url = git::get(None, &["remote", "get-url", &r]).unwrap_or_default();
                let state = commands::remote_state(cfg, &url);
                (r, url, state)
            })
            .collect();
        Some(Self {
            name,
            branch,
            ahead_behind,
            dirty,
            profile: commands::identity_profile(cfg, None),
            author,
            remotes,
        })
    }
}

struct App {
    cfg: Config,
    repo: Option<RepoInfo>,
    col: usize,
    states: [ListState; 2],
    message: Option<Line<'static>>,
    /// A newer release, as the once-a-day check last recorded it.
    update: Option<Version>,
    /// The release Update installed: it runs from the next start of gg.
    updated_to: Option<Version>,
}

/// The two action columns. The left one depends on whether we're inside a repository: its Git
/// actions when we are, the "new repository" menu (Init / Clone) when we are not.
fn columns(has_repo: bool) -> [&'static [Entry]; 2] {
    [if has_repo { GIT } else { CREATE }, ACCOUNTS]
}

fn first_item(entries: &[Entry]) -> usize {
    entries
        .iter()
        .position(|e| matches!(e, Entry::Item { .. }))
        .unwrap_or(0)
}

fn color_of(cfg: &Config, name: &str) -> Color {
    PALETTE[ui::profile_index(cfg, name)]
}

fn badge(cfg: &Config, name: &str) -> Span<'static> {
    Span::styled(format!("● {name}"), Style::new().fg(color_of(cfg, name)).bold())
}

impl App {
    fn new() -> Result<Self> {
        let cfg = Config::load()?;
        let repo = RepoInfo::load(&cfg);
        let mut states = [ListState::default(), ListState::default()];
        for (s, entries) in states.iter_mut().zip(columns(repo.is_some())) {
            s.select(Some(first_item(entries)));
        }
        // The left column is always usable now (Git actions, or the create menu), so focus it.
        let col = 0;
        Ok(Self {
            cfg,
            repo,
            col,
            states,
            message: None,
            update: update::cached_update(),
            updated_to: None,
        })
    }

    fn refresh(&mut self) -> Result<()> {
        self.cfg = Config::load()?;
        self.update = update::cached_update();
        let had_repo = self.repo.is_some();
        self.repo = RepoInfo::load(&self.cfg);
        if self.repo.is_some() && !had_repo {
            // Just moved into a repository (a clone/init): its actions are what's next.
            self.col = 0;
        }
        Ok(())
    }

    fn selected(&self) -> Option<&'static Entry> {
        let i = self.states[self.col].selected()?;
        columns(self.repo.is_some())[self.col].get(i)
    }

    fn switch(&mut self) {
        self.col = 1 - self.col;
    }

    fn step(&mut self, delta: isize) {
        let entries = columns(self.repo.is_some())[self.col];
        let n = entries.len() as isize;
        let mut i = self.states[self.col].selected().unwrap_or(0) as isize;
        for _ in 0..n {
            i = (i + delta).rem_euclid(n);
            if matches!(entries[i as usize], Entry::Item { .. }) {
                break;
            }
        }
        self.states[self.col].select(Some(i as usize));
    }

    fn jump(&mut self, end: bool) {
        let entries = columns(self.repo.is_some())[self.col];
        let i = if end {
            entries
                .iter()
                .rposition(|e| matches!(e, Entry::Item { .. }))
                .unwrap_or(0)
        } else {
            first_item(entries)
        };
        self.states[self.col].select(Some(i));
    }

    /// Selects the item bound to a hotkey and returns its action. The focused column is searched
    /// first, so a key both columns use (e.g. `i`, `o`) resolves to the one in view.
    fn hotkey(&mut self, c: char) -> Option<Action> {
        let cols = columns(self.repo.is_some());
        for col in [self.col, 1 - self.col] {
            for (i, e) in cols[col].iter().enumerate() {
                if let Entry::Item { key, action, .. } = e
                    && *key == c
                {
                    self.col = col;
                    self.states[col].select(Some(i));
                    return Some(*action);
                }
            }
        }
        None
    }
}

pub fn run() -> Result<()> {
    let mut app = App::new()?;
    // So a release shows up in the dashboard itself, not only after leaving it.
    update::refresh_in_background(app.cfg.update_check != Some(false));
    interactive::DASHBOARD.store(true, Ordering::SeqCst);
    let original = interactive::save_tty();
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, &mut app, original);
    ratatui::restore();
    interactive::restore_tty(original);
    interactive::DASHBOARD.store(false, Ordering::SeqCst);
    result
}

fn event_loop(terminal: &mut DefaultTerminal, app: &mut App, original: Option<interactive::TtyState>) -> Result<()> {
    loop {
        terminal.draw(|f| draw(f, app))?;
        // Wake up now and then to notice the background check finding a release.
        if !event::poll(Duration::from_secs(2))? {
            app.update = update::cached_update();
            continue;
        }
        let Event::Key(key) = event::read()? else { continue };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let action = match handle_key(app, key) {
            Some(Action::Quit) => return Ok(()),
            Some(a) => a,
            None => continue,
        };
        let label = match app.selected() {
            Some(Entry::Item { label, .. }) => *label,
            _ => "gg",
        };
        // Actions that start with a form (Clone, Init) ask it here, over the dashboard.
        let given = match interactive::form_for(&app.cfg, action) {
            None => None,
            Some(Err(e)) => {
                app.message = Some(failed(label, &e));
                continue;
            }
            Some(Ok(f)) => match form::run_over(terminal, f, |frame| draw(frame, app))? {
                Some(answers) => Some(answers),
                None => {
                    app.message = Some(cancelled(label));
                    continue;
                }
            },
        };
        run_suspended(terminal, app, action, label, original, given)?;
    }
}

fn handle_key(app: &mut App, key: KeyEvent) -> Option<Action> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Some(Action::Quit);
    }
    match key.code {
        KeyCode::Esc => Some(Action::Quit),
        KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
            app.switch();
            None
        }
        KeyCode::Up | KeyCode::Char('K') => {
            app.step(-1);
            None
        }
        KeyCode::Down | KeyCode::Char('J') => {
            app.step(1);
            None
        }
        KeyCode::Home => {
            app.jump(false);
            None
        }
        KeyCode::End => {
            app.jump(true);
            None
        }
        KeyCode::Enter => match app.selected() {
            Some(Entry::Item { action, .. }) => Some(*action),
            _ => None,
        },
        KeyCode::Char(c) => app.hotkey(c.to_ascii_lowercase()),
        _ => None,
    }
}

fn run_suspended(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    action: Action,
    label: &str,
    original: Option<interactive::TtyState>,
    given: Option<Fields>,
) -> Result<()> {
    terminal::disable_raw_mode()?;
    interactive::restore_tty(original);
    execute!(io::stdout(), terminal::LeaveAlternateScreen, cursor::Show)?;
    println!("{}\n", ui::banner(label));

    let outcome = Config::load().and_then(|mut cfg| interactive::run_action(&mut cfg, action, given));
    // Child programs (ssh-keygen, git, editors) may die mid-prompt with echo turned off.
    interactive::restore_tty(original);
    let pause = match &outcome {
        Ok(shown) => *shown,
        Err(e) => {
            eprintln!("{}", ui::fail(format!("{e:#}")));
            true
        }
    };
    if pause {
        print!("\n{}", ui::dim("Press any key to return to gg…"));
        io::stdout().flush()?;
        terminal::enable_raw_mode()?;
        loop {
            if let Event::Key(k) = event::read()?
                && k.kind == KeyEventKind::Press
            {
                break;
            }
        }
        // Raw mode: "\r\n" ends the line so the shell prompt after leaving gg starts on its own line.
        print!("\r\n");
        io::stdout().flush()?;
    }

    execute!(io::stdout(), terminal::EnterAlternateScreen)?;
    terminal::enable_raw_mode()?;
    terminal.clear()?;
    app.refresh()?;
    // self-update only succeeds with a newer release known by installing it.
    if action == Action::Update && outcome.is_ok() && app.update.is_some() {
        app.updated_to = app.update;
    }
    let g = ui::glyphs();
    app.message = Some(match outcome {
        Ok(true) => Line::from(vec![
            format!(" {} ", g.check).green().bold(),
            Span::raw(format!("{label} finished")),
        ]),
        Ok(false) => cancelled(label),
        Err(e) => failed(label, &e),
    });
    Ok(())
}

fn cancelled(label: &str) -> Line<'static> {
    Line::from(vec![" · ".dark_gray(), format!("{label} cancelled").dark_gray()])
}

fn failed(label: &str, e: &anyhow::Error) -> Line<'static> {
    Line::from(vec![
        format!(" {} ", ui::glyphs().cross).red().bold(),
        Span::raw(format!("{label}: {e:#}")),
    ])
}

fn pane(title: &str, focused: bool) -> Block<'static> {
    let color = if focused { ACCENT } else { Color::DarkGray };
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(color))
        .title(Line::from(format!(" {title} ")).style(Style::new().fg(color).bold()))
        .padding(Padding::horizontal(1))
}

/// Space between columns in the Repository and Profiles panes.
const GAP: &str = "   ";

/// Pads a span with trailing spaces to `width` display cells, keeping its style.
fn padded(span: Span<'static>, width: usize) -> Span<'static> {
    let fill = width.saturating_sub(span.width());
    Span::styled(format!("{}{}", span.content, " ".repeat(fill)), span.style)
}

fn repo_lines(app: &App) -> Vec<Line<'static>> {
    let Some(r) = &app.repo else {
        return vec![
            Line::from("Not inside a Git repository".bold()),
            Line::from(vec!["new clones use ".dark_gray(), default_span(&app.cfg)]),
            Line::from("press i to init or o to clone, or cd into a repository".dark_gray()),
        ];
    };
    let g = ui::glyphs();

    // Left column of labels: "repo", "user", then one row per remote, named after it.
    let label_w = r
        .remotes
        .iter()
        .map(|(n, ..)| n.chars().count())
        .chain([4])
        .max()
        .unwrap_or(4);
    let label = |s: &str| padded(s.to_string().dark_gray(), label_w + GAP.len());

    let mut head = vec![
        label("repo"),
        r.name.clone().bold(),
        format!("{GAP}{} ", g.branch).dark_gray(),
        r.branch.clone().cyan(),
    ];
    if let Some((ahead, behind)) = r.ahead_behind {
        if ahead > 0 {
            head.push(format!("{GAP}↑{ahead}").green());
        }
        if behind > 0 {
            head.push(format!("{GAP}↓{behind}").light_yellow());
        }
        if ahead == 0 && behind == 0 {
            head.push(format!("{GAP}in sync").dark_gray());
        }
    }
    head.push(if r.dirty > 0 {
        format!("{GAP}{} {} changed", g.edit, r.dirty).light_yellow()
    } else {
        format!("{GAP}{} clean", g.check).green()
    });

    let who = match &r.profile {
        Some(p) => badge(&app.cfg, p),
        None => format!("{} no profile (press r)", g.warn).light_yellow().bold(),
    };
    let mut lines = vec![
        Line::from(head),
        Line::from(vec![label("user"), who, GAP.into(), r.author.clone().dark_gray()]),
    ];
    if r.remotes.is_empty() {
        lines.push(Line::from(vec![
            label(""),
            "no remotes (press a to add one)".dark_gray(),
        ]));
    }
    let url_w = r.remotes.iter().map(|(_, u, _)| u.chars().count()).max().unwrap_or(0);
    for (name, url, state) in &r.remotes {
        let tag = match state {
            RemoteState::Profile(p) if r.profile.as_ref().is_some_and(|i| i != p) => {
                format!("{} {p} ≠ identity", g.warn).light_yellow()
            }
            RemoteState::Profile(p) => Span::styled(format!("{} {p}", g.check), Style::new().fg(color_of(&app.cfg, p))),
            RemoteState::Direct(h) => format!("{} {h} directly", g.warn).light_yellow(),
            RemoteState::Unmanaged => "· unmanaged".dark_gray(),
        };
        lines.push(Line::from(vec![
            label(name),
            padded(url.clone().dark_gray(), url_w + GAP.len()),
            tag,
        ]));
    }
    lines
}

fn default_span(cfg: &Config) -> Span<'static> {
    cfg.default
        .as_deref()
        .map(|d| badge(cfg, d))
        .unwrap_or_else(|| "no default".dark_gray())
}

/// One row per profile, in columns: default marker, name, key status, GitHub user (last, as most
/// profiles have none and an empty middle column would leave a wide gap).
fn profile_lines(app: &App) -> Vec<Line<'static>> {
    let cfg = &app.cfg;
    let g = ui::glyphs();
    let user_of = |p: &crate::config::Profile| p.username.as_deref().map(|u| format!("@{u}")).unwrap_or_default();
    let name_w = cfg.profiles.keys().map(|n| badge(cfg, n).width()).max().unwrap_or(0);
    let mut lines: Vec<Line> = cfg
        .profiles
        .iter()
        .map(|(name, p)| {
            let star = if cfg.default.as_deref() == Some(name) {
                format!("{} ", g.star).light_yellow()
            } else {
                "  ".into()
            };
            let user = format!("{GAP}{}", user_of(p)).dark_gray();
            let key = if p.key_path().exists() {
                format!("{} key", g.check).green()
            } else {
                format!("{} key", g.cross).red()
            };
            Line::from(vec![star, padded(badge(cfg, name), name_w + GAP.len()), key, user])
        })
        .collect();
    if lines.is_empty() {
        lines.push(Line::from("no profiles (press n)".dark_gray()));
    }
    lines
}

fn list_widget(app: &App, col: usize, title: &str) -> List<'static> {
    let focused = app.col == col;
    let items: Vec<ListItem> = columns(app.repo.is_some())[col]
        .iter()
        .map(|e| match e {
            Entry::Header(h) => ListItem::new(Line::from(h.to_uppercase().dark_gray().bold())),
            Entry::Item { key, label, action, .. } => {
                let mut spans = vec![
                    Span::styled(format!(" {key} "), Style::new().fg(ACCENT).bold()),
                    Span::styled(label.to_string(), Style::new()),
                ];
                if *action == Action::Update
                    && app.updated_to.is_none()
                    && let Some(v) = app.update
                {
                    spans.push(format!(" → v{v}").light_yellow().bold());
                }
                ListItem::new(Line::from(spans))
            }
        })
        .collect();
    let highlight = if focused {
        Style::new().bg(ACCENT).fg(Color::Black).add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::DIM)
    };
    List::new(items)
        .block(pane(title, focused))
        .highlight_style(highlight)
        .highlight_symbol(if focused {
            format!("{} ", ui::glyphs().pointer)
        } else {
            "  ".into()
        })
        .highlight_spacing(HighlightSpacing::Always)
}

fn draw(f: &mut ratatui::Frame, app: &App) {
    let repo = repo_lines(app);
    let profiles = profile_lines(app);
    let top_h = (repo.len().max(profiles.len()) as u16 + 2).clamp(4, 9);
    let [left_col, _] = columns(app.repo.is_some());
    let body_h = left_col.len().max(ACCOUNTS.len()) as u16 + 2;

    // The Min(0) spacer absorbs any extra height, pinning the footer to the bottom of the terminal.
    let [title, top, body, info, _spacer, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(top_h),
        Constraint::Max(body_h),
        Constraint::Length(4),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(f.area());

    let mut title_spans = vec![
        " gg ".black().on_cyan().bold(),
        " git account switcher".cyan().bold(),
        "  ·  ".dark_gray(),
        format!("v{}", crate::update::CURRENT).dark_gray(),
        "  ·  ".dark_gray(),
        Span::raw(if app.repo.is_some() {
            "repository"
        } else {
            "no repository"
        })
        .dark_gray(),
    ];
    if let Some(v) = app.updated_to {
        title_spans.push(
            format!("  {} updated to v{v}: restart gg to use it", ui::glyphs().check)
                .green()
                .bold(),
        );
    } else if let Some(latest) = app.update {
        title_spans.push(
            format!("  ↑ v{latest} available: press l to update")
                .light_yellow()
                .bold(),
        );
    }
    f.render_widget(Line::from(title_spans), title);

    let [repo_area, prof_area] =
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(top);
    f.render_widget(Paragraph::new(repo).block(pane("Repository", false)), repo_area);
    let config = crate::config::config_path()
        .map(|p| crate::config::tilde(&p))
        .unwrap_or_default();
    let prof_block =
        pane("Profiles", false).title_bottom(Line::from(format!(" {config} ")).dark_gray().right_aligned());
    f.render_widget(Paragraph::new(profiles).block(prof_block), prof_area);

    let [left, right] = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(body);
    let git_list = list_widget(app, 0, if app.repo.is_some() { "Git" } else { "New repository" });
    let acc_list = list_widget(app, 1, "Accounts & SSH");
    // The lists are short enough to never scroll, so their state needn't outlive the frame.
    f.render_stateful_widget(git_list, left, &mut app.states[0].clone());
    f.render_stateful_widget(acc_list, right, &mut app.states[1].clone());

    draw_info(f, app, info);

    let hint =
        |k: &'static str, d: &'static str| vec![format!(" {k} ").black().on_dark_gray(), format!(" {d}  ").dark_gray()];
    let mut spans = Vec::new();
    for (k, d) in [
        ("←→", "column"),
        ("↑↓", "move"),
        (ui::glyphs().enter, "run"),
        ("key", "shortcut"),
        ("esc", "quit"),
    ] {
        spans.extend(hint(k, d));
    }
    f.render_widget(Line::from(spans), footer);
}

fn draw_info(f: &mut ratatui::Frame, app: &App, area: Rect) {
    let desc = match app.selected() {
        Some(Entry::Item { desc, .. }) => *desc,
        _ => "",
    };
    let mut lines = vec![Line::from(desc.italic())];
    if let Some(m) = &app.message {
        lines.push(m.clone());
    }
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(Color::DarkGray))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Show the most recent message when only one line fits.
    let skip = lines.len().saturating_sub(inner.height as usize);
    f.render_widget(Paragraph::new(lines.split_off(skip)).wrap(Wrap { trim: true }), inner);
}
