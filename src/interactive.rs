use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use console::style;
use dialoguer::theme::ColorfulTheme;
use dialoguer::{Confirm, Input, Select};

use crate::commands;
use crate::config::{
    Config, Profile, check_author, check_email, check_host_name, check_key_path, check_profile_name, config_path,
};
use crate::form::{self, Field, Fields, Form};
use crate::ssh::KeyMatch;
use crate::{gh, git, ssh};

pub fn is_tty() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

fn require_tty(what: &str) -> Result<()> {
    if !is_tty() {
        bail!("{what} needs an interactive terminal; see `gg --help` for non-interactive options");
    }
    install_interrupt_handler();
    Ok(())
}

/// Terminal settings (echo, line mode, ...) that child programs or a Ctrl-C may leave changed.
#[cfg(unix)]
pub type TtyState = libc::termios;
#[cfg(windows)]
pub type TtyState = u32;

/// Snapshot of the terminal settings, if stdin is a terminal.
#[cfg(unix)]
pub fn save_tty() -> Option<TtyState> {
    // SAFETY: tcgetattr only writes into the zeroed struct we own.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        (libc::tcgetattr(libc::STDIN_FILENO, &mut t) == 0).then_some(t)
    }
}

#[cfg(unix)]
pub fn restore_tty(saved: Option<TtyState>) {
    if let Some(t) = saved {
        // SAFETY: applies attributes previously read from the same descriptor.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t) };
    }
}

/// Console input mode of `CONIN$`, if there is a console.
#[cfg(windows)]
pub fn save_tty() -> Option<TtyState> {
    use crossterm_winapi::{ConsoleMode, Handle};
    Handle::current_in_handle()
        .and_then(|h| ConsoleMode::from(h).mode())
        .ok()
}

#[cfg(windows)]
pub fn restore_tty(saved: Option<TtyState>) {
    use crossterm_winapi::{ConsoleMode, Handle};
    if let (Some(mode), Ok(h)) = (saved, Handle::current_in_handle()) {
        let _ = ConsoleMode::from(h).set_mode(mode);
    }
}

pub static DASHBOARD: AtomicBool = AtomicBool::new(false);
static PROMPTING: AtomicBool = AtomicBool::new(false);
static CANCELLED: AtomicBool = AtomicBool::new(false);
/// The dashboard moved into a repository cloned from it (see `Action::Clone`).
pub static SWITCHED: AtomicBool = AtomicBool::new(false);
/// A shell started by `open_shell` owns the terminal; its Ctrl-C is not ours.
static CHILD_SHELL: AtomicBool = AtomicBool::new(false);

/// Runs a dialoguer prompt so that a Ctrl-C in the dashboard cancels it as `ErrorKind::Interrupted`.
/// On Unix the read itself fails that way. On Windows the console turns Ctrl-C into a control
/// event and the read keeps blocking, so the handler marks the prompt cancelled and feeds it an
/// Enter key, which ends every prompt kind we use.
fn prompt<T>(f: impl FnOnce() -> dialoguer::Result<T>) -> Result<T> {
    CANCELLED.store(false, Ordering::SeqCst);
    PROMPTING.store(true, Ordering::SeqCst);
    let r = f();
    PROMPTING.store(false, Ordering::SeqCst);
    if CANCELLED.swap(false, Ordering::SeqCst) {
        return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
    }
    Ok(r?)
}

#[cfg(windows)]
fn send_enter_key() {
    use windows_sys::Win32::System::Console::{
        GetStdHandle, INPUT_RECORD, INPUT_RECORD_0, KEY_EVENT, KEY_EVENT_RECORD, KEY_EVENT_RECORD_0, STD_INPUT_HANDLE,
        WriteConsoleInputW,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;

    let key = |down| INPUT_RECORD {
        EventType: KEY_EVENT as u16,
        Event: INPUT_RECORD_0 {
            KeyEvent: KEY_EVENT_RECORD {
                bKeyDown: down,
                wRepeatCount: 1,
                wVirtualKeyCode: VK_RETURN,
                wVirtualScanCode: 0x1C,
                uChar: KEY_EVENT_RECORD_0 {
                    UnicodeChar: u16::from(b'\r'),
                },
                dwControlKeyState: 0,
            },
        },
    };
    let records = [key(1), key(0)];
    let mut written = 0;
    // SAFETY: `records` outlives the call and its length matches the count passed.
    unsafe {
        WriteConsoleInputW(
            GetStdHandle(STD_INPUT_HANDLE),
            records.as_ptr(),
            records.len() as u32,
            &mut written,
        );
    }
}

/// On Ctrl-C (prompts raise SIGINT even in raw mode), put the terminal back the way we found it:
/// original termios (echo, line mode) and a visible cursor.
fn install_interrupt_handler() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let saved = save_tty();
        let _ = ctrlc::set_handler(move || {
            if CHILD_SHELL.load(Ordering::SeqCst) {
                return;
            }
            // In the dashboard a Ctrl-C only cancels the current prompt (see `run_action`).
            if DASHBOARD.load(Ordering::SeqCst) {
                if PROMPTING.load(Ordering::SeqCst) {
                    CANCELLED.store(true, Ordering::SeqCst);
                    #[cfg(windows)]
                    send_enter_key();
                }
                return;
            }
            restore_tty(saved);
            let _ = ratatui::crossterm::execute!(std::io::stderr(), ratatui::crossterm::cursor::Show);
            eprintln!();
            std::process::exit(130);
        });
    });
}

/// Prompt prefixes use the same glyphs as `ui::ok` / `ui::fail`, so answered prompts and
/// status lines share one check/cross style.
/// Asks whether to continue working inside a freshly cloned repository.
pub fn offer_switch(dir: &Path) -> Result<bool> {
    install_interrupt_handler();
    println!();
    confirm(&format!("Switch to '{}' to work in it?", dir.display()), true)
}

/// A process can't change its parent shell's directory, so this starts a new shell in `dir`
/// (`$SHELL` on Unix, PowerShell on Windows) and returns its exit code once the user leaves it.
pub fn open_shell(dir: &Path) -> Result<i32> {
    let shell = shell_program();
    println!(
        "{}",
        crate::ui::dim(format!(
            "Starting {} in {} (type `exit` to return to the previous directory)",
            shell.display(),
            dir.display()
        ))
    );
    let mut cmd = std::process::Command::new(&shell);
    if cfg!(windows) {
        cmd.arg("-NoLogo");
    }
    CHILD_SHELL.store(true, Ordering::SeqCst);
    let status = cmd.current_dir(dir).status();
    CHILD_SHELL.store(false, Ordering::SeqCst);
    let status = status.map_err(|e| anyhow::anyhow!("could not start {}: {e}", shell.display()))?;
    Ok(status.code().unwrap_or(0))
}

fn shell_program() -> PathBuf {
    if cfg!(windows) {
        let on_path = |exe: &str| {
            std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(exe).is_file()))
        };
        return PathBuf::from(if on_path("pwsh.exe") {
            "pwsh.exe"
        } else {
            "powershell.exe"
        });
    }
    std::env::var_os("SHELL")
        .filter(|s| !s.is_empty())
        .map_or_else(|| PathBuf::from("/bin/sh"), PathBuf::from)
}

fn theme() -> ColorfulTheme {
    let g = crate::ui::glyphs();
    ColorfulTheme {
        success_prefix: style(g.check.to_string()).for_stderr().green().bold(),
        error_prefix: style(g.cross.to_string()).for_stderr().red().bold(),
        ..ColorfulTheme::default()
    }
}

pub fn input_text(prompt: &str, default: &str) -> Result<String> {
    require_tty(prompt)?;
    input(prompt, default, false)
}

fn input(label: &str, default: &str, allow_empty: bool) -> Result<String> {
    let t = theme();
    // Empty answers always reach the validator (rather than dialoguer silently re-asking), so the
    // Enter key sent on a Windows Ctrl-C ends the prompt even for required fields.
    let mut i = Input::<String>::with_theme(&t)
        .with_prompt(label)
        .allow_empty(true)
        .validate_with(|v: &String| {
            if allow_empty || !v.trim().is_empty() || CANCELLED.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err("a value is required")
            }
        });
    if !default.is_empty() {
        i = i.default(default.to_string());
    }
    Ok(prompt(|| i.interact_text())?.trim().to_string())
}

pub fn confirm(label: &str, default: bool) -> Result<bool> {
    prompt(|| {
        Confirm::with_theme(&theme())
            .with_prompt(label)
            .default(default)
            .interact()
    })
}

fn select(label: &str, items: &[String], default: usize) -> Result<Option<usize>> {
    prompt(|| {
        Select::with_theme(&theme())
            .with_prompt(label)
            .items(items)
            .default(default)
            .interact_opt()
    })
}

/// What a profile form does with the profile's name.
#[derive(Clone, Copy)]
pub enum ProfileName<'a> {
    /// A new profile; its name is asked, starting from this suggestion.
    Ask(&'a str),
    /// A new profile whose name is already chosen (`gg profile add <name>`).
    Given(&'a str),
    /// An existing profile being edited.
    Editing(&'a str),
}

/// The error a cancelled form ends a command with: exit code 130, as for Ctrl-C.
pub fn cancelled() -> anyhow::Error {
    std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled").into()
}

/// Asks for a profile's details on one form. `None`: cancelled.
///
/// Key pairs already in ~/.ssh that no profile uses are offered as the profile's key. One that
/// fits is chosen to start with: a key the account lists on its host (github.com and gitlab.com
/// publish them, checked when the username is known up front), else one whose comment holds the
/// email (`ssh-keygen -C` writes it there), else one whose file name or comment holds the username.
pub fn profile_form(cfg: &Config, name: ProfileName, base: Profile) -> Result<Option<(String, Profile)>> {
    require_tty("entering profile details")?;
    let (title, fixed, suggested) = match name {
        ProfileName::Ask(s) => ("New profile".to_string(), None, s),
        ProfileName::Given(n) => (format!("New profile '{n}'"), Some(n), n),
        ProfileName::Editing(n) => (format!("Edit profile '{n}'"), Some(n), n),
    };
    let editing = matches!(name, ProfileName::Editing(_));
    // An alias and key still at their name-based defaults follow the name as it is typed.
    let generated = Profile::with_defaults(suggested);
    let derived_alias = !editing && base.ssh_alias == generated.ssh_alias;
    let derived_key = !editing && base.ssh_key == generated.ssh_key;
    let has_key = base.key_path().exists();

    let keys = ssh::unused_keys(cfg);
    // Worth a network lookup only when a key is still to be chosen.
    let checked_user = base
        .username
        .clone()
        .filter(|_| !has_key && !keys.is_empty() && ssh::lists_keys(&base.hostname));
    let registered = match &checked_user {
        Some(u) => {
            println!(
                "{}",
                crate::ui::dim(format!("Looking up the SSH keys @{u} has on {}…", base.hostname))
            );
            ssh::registered_keys(&base.hostname, u).unwrap_or_default()
        }
        None => Vec::new(),
    };

    let mut fields = Vec::new();
    if fixed.is_none() {
        let taken: Vec<String> = cfg.profiles.keys().cloned().collect();
        fields.push(
            Field::text("profile", "Profile name")
                .value(suggested)
                .help("A short name for this account, e.g. personal or work")
                .check(move |v| {
                    check_profile_name(v)?;
                    if taken.iter().any(|t| t == v) {
                        return Err(format!("profile '{v}' already exists"));
                    }
                    Ok(())
                }),
        );
    }
    fields.push(
        Field::text("author", "Commit author name")
            .value(&base.name)
            .check(check_author)
            .help("user.name in your commits"),
    );
    fields.push(
        Field::text("email", "Commit author email")
            .value(&base.email)
            .check(check_email)
            .help("user.email in your commits"),
    );
    fields.push(
        Field::text("username", "Account username")
            .value(base.username.as_deref().unwrap_or(""))
            .optional()
            .help("Optional: your login on the host, so `gg ssh test` can check which account a key signs in as"),
    );
    fields.push(
        Field::text("host", "Git host")
            .value(&base.hostname)
            .check(|v| check_host_name("hostname", v))
            .help("e.g. github.com, gitlab.com or your company's server"),
    );
    let others: Vec<(String, String)> = cfg
        .profiles
        .iter()
        .filter(|(n, _)| !(editing && Some(n.as_str()) == fixed))
        .map(|(n, p)| (n.clone(), p.ssh_alias.clone()))
        .collect();
    let alias = Field::text("alias", "SSH host alias")
        .help("The Host gg adds to ~/.ssh/config for this account")
        .check(move |v| {
            check_host_name("SSH alias", v)?;
            if let Some((n, _)) = others.iter().find(|(_, a)| a == v) {
                return Err(format!("SSH alias '{v}' is already used by profile '{n}'"));
            }
            Ok(())
        });
    fields.push(if derived_alias {
        alias
    } else {
        alias.value(&base.ssh_alias)
    });
    if !keys.is_empty() {
        fields.push(Field::choice("keysrc", "SSH key", Vec::new(), 0));
    }
    let key = Field::text("key", "Key file")
        .check(check_key_path)
        .help("The private key; when it doesn't exist yet, gg can generate it");
    fields.push(if derived_key { key } else { key.value(&base.ssh_key) });

    let key_list = keys.clone();
    let fixed_name = fixed.map(str::to_string);
    let form = Form::new(&title, "Save", fields).on_change(move |f| {
        let name = fixed_name.clone().unwrap_or_else(|| f.text("profile"));
        let d = Profile::with_defaults(&name);
        if derived_alias {
            f.set_default("alias", &d.ssh_alias);
        }
        if derived_key {
            f.set_default("key", &d.ssh_key);
        }
        if key_list.is_empty() {
            return;
        }
        let email = f.text("email");
        let user = Some(f.text("username")).filter(|u| !u.is_empty());
        let host = f.text("host");
        // The account's listed keys count only while the username is the one they were read for.
        let same_user = matches!((&user, &checked_user), (Some(u), Some(c)) if u.eq_ignore_ascii_case(c));
        let reg: &[String] = if same_user { &registered } else { &[] };
        let matches: Vec<KeyMatch> = key_list
            .iter()
            .map(|k| k.matches(&email, user.as_deref(), reg))
            .collect();
        let mut options = vec![if has_key {
            "The key file below".to_string()
        } else {
            "A new key, at the path below".to_string()
        }];
        options.extend(
            key_list
                .iter()
                .zip(&matches)
                .map(|(k, m)| k.label(*m, user.as_deref(), &host)),
        );
        f.set_options("keysrc", options);
        if !f.changed("keysrc") {
            let best = matches
                .iter()
                .enumerate()
                .filter(|(_, m)| **m > KeyMatch::None)
                .max_by_key(|(i, m)| (**m, std::cmp::Reverse(*i)))
                .map(|(i, _)| i + 1);
            f.select("keysrc", if has_key { 0 } else { best.unwrap_or(0) });
        }
        let chosen = f.choice("keysrc");
        f.set_hidden("key", chosen > 0);
        let help = match chosen.checked_sub(1).map(|i| matches[i]) {
            None => format!(
                "←→ to use one of the {} key(s) already in ~/.ssh instead",
                key_list.len()
            ),
            Some(KeyMatch::Registered) => format!("This key is on {host}: the account already accepts it"),
            Some(KeyMatch::Email) => "Its comment is this profile's email: likely made for this account".into(),
            Some(KeyMatch::Username) => {
                "Its name or comment mentions the username: likely made for this account".into()
            }
            Some(KeyMatch::None) => "An existing key no profile uses yet".into(),
        };
        f.set_help("keysrc", &help);
    });

    let Some(f) = form::run(form)? else {
        return Ok(None);
    };
    let name = fixed.map_or_else(|| f.text("profile"), str::to_string);
    let found = if keys.is_empty() {
        None
    } else {
        f.choice("keysrc").checked_sub(1).map(|i| keys[i].path.clone())
    };
    let user = f.text("username");
    let p = Profile {
        name: f.text("author"),
        email: f.text("email"),
        hostname: f.text("host"),
        ssh_alias: f.text("alias"),
        ssh_key: found.unwrap_or_else(|| f.text("key")),
        username: Some(user).filter(|u| !u.is_empty()),
    };
    p.validate()?;
    Ok(Some((name, p)))
}

/// A choice of profile, standing for the profile names.
fn profile_choice(cfg: &Config, key: &'static str, label: &str, preselect: Option<&str>) -> Field {
    let names: Vec<String> = cfg.profiles.keys().cloned().collect();
    let labels = cfg
        .profiles
        .iter()
        .map(|(n, p)| format!("{n} · {} <{}>", p.name, p.email))
        .collect();
    let selected = preselect.and_then(|d| names.iter().position(|n| n == d)).unwrap_or(0);
    Field::choice_of(key, label, labels, names, selected)
}

/// The directory `git clone` makes for a repository: its last path part, without `.git`.
fn clone_dir_of(repo: &str) -> String {
    let last = repo
        .trim()
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap_or("");
    last.strip_suffix(".git").unwrap_or(last).to_string()
}

pub fn clone_form(cfg: &Config) -> Result<Form> {
    cfg.ensure_profiles()?;
    Ok(Form::new(
        "Clone a repository",
        "Clone",
        vec![
            Field::text("repo", "Repository").help("owner/repo, or an SSH or HTTPS URL"),
            profile_choice(cfg, "profile", "Clone as", cfg.default.as_deref())
                .help("The account to clone with: its SSH key and commit identity"),
            Field::text("dir", "Directory")
                .optional()
                .help("Where to clone it; empty for the repository's name"),
        ],
    )
    .on_change(|f| {
        let dir = clone_dir_of(&f.text("repo"));
        f.set_default("dir", &dir);
    }))
}

pub fn init_form(cfg: &Config) -> Result<Form> {
    cfg.ensure_profiles()?;
    let profiles: Vec<Profile> = cfg.profiles.values().cloned().collect();
    let accounts: Vec<Option<gh::Account>> = profiles
        .iter()
        .map(|p| gh::available().then(|| gh::account_for(p)).flatten())
        .collect();
    let cwd = std::env::current_dir()?;
    let here = cwd.clone();
    Ok(Form::new(
        "New repository",
        "Create",
        vec![
            profile_choice(cfg, "profile", "Owner account", cfg.default.as_deref())
                .help("The account the repository belongs to: its SSH key and commit identity"),
            Field::text("owner", "Owner").help("The user or organization on the host"),
            Field::text("repo", "Repository name")
                .help("Letters, digits, '-', '_' and '.'")
                .check(move |v| {
                    valid_repo_name(v).map_err(str::to_string)?;
                    let dir = here.join(v);
                    if dir.exists() && dir.read_dir().is_ok_and(|mut d| d.next().is_some()) {
                        return Err(format!("{} already exists and is not empty", dir.display()));
                    }
                    Ok(())
                }),
            Field::text("branch", "Default branch").default("main"),
            Field::choice("conn", "Connection", vec!["SSH".into(), "HTTPS".into()], 0)
                .help("SSH signs in with the profile's key; HTTPS with your credential helper"),
            Field::toggle("readme", "README + first commit", true),
            Field::toggle("create", "Create on GitHub", true).hidden(true),
            Field::choice("vis", "Visibility", vec!["Private".into(), "Public".into()], 0).hidden(true),
            Field::note("origin", "origin"),
            Field::note("folder", "folder"),
        ],
    )
    .on_change(move |f| {
        let i = f.choice("profile");
        let p = &profiles[i];
        f.set_default("owner", p.username.as_deref().unwrap_or(""));
        let acc = &accounts[i];
        f.set_hidden("create", acc.is_none());
        if let Some(a) = acc {
            f.set_label("create", &format!("Create on {}", a.host));
            f.set_help("create", &format!("With gh, signed in as {}", a.user));
        }
        let create = acc.is_some() && f.toggle("create");
        f.set_hidden("vis", !create);
        let or = |v: String, placeholder: &str| if v.is_empty() { placeholder.to_string() } else { v };
        let repo = or(f.text("repo"), "<name>");
        let slug = format!("{}/{repo}", or(f.text("owner"), "<owner>"));
        let url = if f.choice("conn") == 0 {
            git::ssh_url(p, &slug)
        } else {
            git::https_url(p, &slug)
        };
        f.set_note("origin", &url);
        f.set_note("folder", &cwd.join(&repo).display().to_string());
    }))
}

/// The form an action starts with, for the dashboard to show over itself before running it.
pub fn form_for(cfg: &Config, action: Action) -> Option<Result<Form>> {
    match action {
        Action::Clone => Some(clone_form(cfg)),
        Action::Init => Some(init_form(cfg)),
        _ => None,
    }
}

/// The answers given on the dashboard (printed, so the action's output starts with them), or
/// else the form asked inline. `None`: cancelled.
fn answers(cfg: &Config, given: Option<Fields>, make: fn(&Config) -> Result<Form>) -> Result<Option<Fields>> {
    match given {
        Some(f) => {
            f.print_summary();
            Ok(Some(f))
        }
        None => form::run(make(cfg)?),
    }
}

pub fn pick_profile(cfg: &Config, prompt: &str, preselect: Option<&str>) -> Result<Option<String>> {
    cfg.ensure_profiles()?;
    let names: Vec<&String> = cfg.profiles.keys().collect();
    let items: Vec<String> = cfg
        .profiles
        .iter()
        .map(|(n, p)| format!("{n:<12} {} <{}>  via {}", p.name, p.email, p.ssh_alias))
        .collect();
    let default = preselect
        .and_then(|d| names.iter().position(|n| n.as_str() == d))
        .unwrap_or(0);
    Ok(select(prompt, &items, default)?.map(|i| names[i].clone()))
}

/// Asks for a new profile on the form, pre-filled from a `gh` account's GitHub profile.
fn profile_from_gh(cfg: &Config, acc: &gh::Account) -> Result<Option<(String, Profile)>> {
    let suggested = gh::profile_name_for(&acc.user);
    let mut base = Profile::with_defaults(&suggested);
    fill_from_gh(&mut base, acc);
    profile_form(cfg, ProfileName::Ask(&suggested), base)
}

/// Copies a `gh` account's host and username into `p`, plus the name and email its GitHub
/// profile reports (left as they are when it can't be read).
fn fill_from_gh(p: &mut Profile, acc: &gh::Account) {
    println!(
        "{}",
        crate::ui::dim(format!("Reading {}'s profile on {} with gh…", acc.user, acc.host))
    );
    let d = gh::details(acc).unwrap_or_else(|e| {
        eprintln!(
            "{}",
            crate::ui::warn(format!("could not read the account ({e:#}); enter the details below"))
        );
        gh::Details::default()
    });
    p.hostname = acc.host.clone();
    p.username = Some(acc.user.clone());
    if let Some(n) = d.name {
        p.name = n;
    }
    if let Some(e) = d.email {
        p.email = e;
    }
}

/// Offers `candidates` plus a final "none" entry. `Ok(None)` means Esc was pressed.
fn pick_gh_account<'a>(
    prompt: &str,
    candidates: &'a [gh::Account],
    none: &str,
) -> Result<Option<Option<&'a gh::Account>>> {
    let mut items: Vec<String> = candidates
        .iter()
        .map(|a| format!("{} on {}  (from GitHub CLI)", a.user, a.host))
        .collect();
    items.push(none.to_string());
    Ok(select(prompt, &items, 0)?.map(|i| candidates.get(i)))
}

/// For `gg profile add <name>` without author and email: offers the `gh` accounts that have no
/// profile yet as a starting point. Returns the base profile to prompt with.
pub fn new_profile_base(cfg: &Config, name: &str) -> Result<Profile> {
    let mut p = Profile::with_defaults(name);
    let candidates = if is_tty() { gh::unimported(cfg) } else { Vec::new() };
    if candidates.is_empty() {
        return Ok(p);
    }
    install_interrupt_handler();
    match pick_gh_account("Start from", &candidates, "Enter the details myself")? {
        Some(Some(acc)) => fill_from_gh(&mut p, acc),
        Some(None) => {}
        None => return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "cancelled").into()),
    }
    Ok(p)
}

/// Shows a profile's public key. When `gh` is logged in to the profile's account, offers to add
/// the key there (asking for gh's key permission if needed); otherwise says where to paste it.
pub fn share_public_key(name: &str, p: &Profile) -> Result<()> {
    ssh::show_public_key(p)?;
    let acc = if is_tty() { gh::account_for(p) } else { None };
    let Some(acc) = acc else {
        ssh::print_key_hint(p);
        return Ok(());
    };
    install_interrupt_handler();
    println!();
    if !confirm(
        &format!("Add this key to the {} account '{}' with gh?", acc.host, acc.user),
        true,
    )? {
        ssh::print_key_hint(p);
        return Ok(());
    }
    let title = format!("gg {name} ({})", p.ssh_alias);
    let key = ssh::public_key_path(p);
    let mut granted = false;
    loop {
        match gh::add_key(&acc, &key, &title) {
            Ok(gh::Upload::Added) => {
                println!(
                    "{}",
                    crate::ui::ok(format!("Key added to {} on {}", acc.user, acc.host))
                );
                return Ok(());
            }
            Ok(gh::Upload::NeedsScope) if !granted => {
                println!(
                    "gh's sign-in for '{}' may not add SSH keys yet (it needs the {} permission).",
                    acc.user,
                    gh::KEY_SCOPE
                );
                if !confirm("Grant it now? gh opens a browser sign-in", true)? {
                    break;
                }
                if let Err(e) = gh::grant_key_scope(&acc) {
                    eprintln!("{}", crate::ui::fail(format!("{e:#}")));
                    break;
                }
                granted = true;
            }
            Ok(gh::Upload::NeedsScope) => {
                eprintln!(
                    "{}",
                    crate::ui::fail(format!("gh still lacks the {} permission", gh::KEY_SCOPE))
                );
                break;
            }
            Err(e) => {
                eprintln!("{}", crate::ui::fail(format!("{e:#}")));
                break;
            }
        }
    }
    ssh::print_key_hint(p);
    Ok(())
}

fn insert_profile(cfg: &mut Config, name: String, p: Profile) -> Result<()> {
    if let Some((other, _)) = cfg.profile_by_alias(&p.ssh_alias) {
        bail!("SSH alias '{}' is already used by profile '{other}'", p.ssh_alias);
    }
    cfg.profiles.insert(name.clone(), p);
    if cfg.default.is_none() {
        cfg.default = Some(name.clone());
    }
    cfg.save()?;
    println!("Saved profile '{name}'.");
    Ok(())
}

pub fn setup(cfg: &mut Config) -> Result<()> {
    require_tty("gg setup")?;
    println!("gg setup — profiles are stored in {}\n", config_path()?.display());

    for h in ssh::detect_hosts() {
        if cfg.profile_by_alias(&h.alias).is_some() {
            continue;
        }
        let (Some(hostname), Some(key)) = (&h.hostname, &h.identity_file) else {
            continue;
        };
        if !confirm(
            &format!(
                "Found SSH host '{}' ({hostname}, key {key}). Create a profile for it?",
                h.alias
            ),
            true,
        )? {
            continue;
        }
        let suggested = h.alias.split_once('-').map_or(h.alias.as_str(), |(_, rest)| rest);
        let mut base = Profile {
            hostname: hostname.clone(),
            ssh_alias: h.alias.clone(),
            ssh_key: key.clone(),
            ..Profile::with_defaults(suggested)
        };
        // Linking the host to its gh account fills in the details and keeps that account from
        // being offered again as a separate profile below.
        let candidates: Vec<gh::Account> = gh::unimported(cfg)
            .into_iter()
            .filter(|a| a.host.eq_ignore_ascii_case(hostname))
            .collect();
        if !candidates.is_empty()
            && let Some(Some(acc)) = pick_gh_account(
                &format!("Which GitHub CLI account does '{}' sign in as?", h.alias),
                &candidates,
                "None of these / not sure",
            )?
        {
            fill_from_gh(&mut base, acc);
            base.hostname = hostname.clone();
        }
        // Esc skips this one.
        if let Some((name, p)) = profile_form(cfg, ProfileName::Ask(suggested), base)? {
            insert_profile(cfg, name, p)?;
        }
    }

    for acc in gh::unimported(cfg) {
        if !confirm(
            &format!(
                "Found GitHub CLI account '{}' ({}). Create a profile for it?",
                acc.user, acc.host
            ),
            true,
        )? {
            continue;
        }
        let Some((name, p)) = profile_from_gh(cfg, &acc)? else {
            continue;
        };
        if let Err(e) = insert_profile(cfg, name, p) {
            eprintln!("error: {e}");
        }
    }

    loop {
        let prompt = if cfg.profiles.is_empty() {
            "Add a profile?"
        } else {
            "Add another profile?"
        };
        if !confirm(prompt, cfg.profiles.is_empty())? {
            break;
        }
        let suggested = if cfg.profiles.is_empty() { "personal" } else { "work" };
        let Some((name, p)) = profile_form(cfg, ProfileName::Ask(suggested), Profile::with_defaults(suggested))? else {
            continue;
        };
        if let Err(e) = insert_profile(cfg, name, p) {
            eprintln!("error: {e}");
        }
    }
    if cfg.profiles.is_empty() {
        println!("No profiles configured.");
        return Ok(());
    }

    if cfg.profiles.len() > 1
        && let Some(d) = pick_profile(cfg, "Default profile for new clones", cfg.default.clone().as_deref())?
    {
        cfg.default = Some(d);
        cfg.save()?;
    }

    let missing: Vec<(String, Profile)> = cfg
        .profiles
        .iter()
        .filter(|(_, p)| !p.key_path().exists())
        .map(|(n, p)| (n.clone(), p.clone()))
        .collect();
    for (name, p) in missing {
        if confirm(
            &format!("SSH key {} for '{name}' does not exist. Generate it?", p.ssh_key),
            true,
        )? {
            ssh::keygen(&p, false)?;
            share_public_key(&name, &p)?;
        }
    }

    ssh::sync(cfg)?;

    if confirm("Test SSH connections now?", true)? {
        commands::ssh_test(cfg, None)?;
    }
    println!("\nDone. Try `gg whoami`, `gg clone owner/repo`, or just `gg`.");
    Ok(())
}

/// Everything the dashboard can run. Returns whether output was produced that the user should read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Status,
    Commit,
    Pull,
    Push,
    Branch,
    Log,
    UseHere,
    RemoteAdd,
    RemoteEdit,
    RemoteDelete,
    Whoami,
    Clone,
    Init,
    Default,
    ProfileAdd,
    ProfileEdit,
    ProfileRemove,
    SshTest,
    SshKeygen,
    SshPubkey,
    Setup,
    Update,
    Quit,
}

pub fn menu() -> Result<i32> {
    require_tty("The interactive menu")?;
    let mut cfg = Config::load()?;
    ssh::auto_sync(&cfg, false);
    if cfg.profiles.is_empty() {
        println!("Welcome to gg! No profiles are configured yet.");
        if !confirm("Run setup now?", true)? {
            return Ok(0);
        }
        setup(&mut cfg)?;
        if cfg.profiles.is_empty() {
            return Ok(0);
        }
    }
    crate::tui::run()?;
    if SWITCHED.load(Ordering::SeqCst) {
        return open_shell(&std::env::current_dir()?);
    }
    Ok(0)
}

fn pick_remote(prompt: &str) -> Result<Option<String>> {
    let remotes = git::remotes(None);
    if remotes.is_empty() {
        println!("No remotes.");
        return Ok(None);
    }
    Ok(select(prompt, &remotes, 0)?.map(|i| remotes[i].clone()))
}

/// Runs an action in the normal (non-TUI) terminal, with the answers to its form when the
/// dashboard already asked them (see [`form_for`]). Ok(false) means it was cancelled.
pub fn run_action(cfg: &mut Config, action: Action, given: Option<Fields>) -> Result<bool> {
    let _ = require_tty("gg");
    match run_action_inner(cfg, action, given) {
        Err(e) if is_interrupt(&e) => {
            println!();
            Ok(false)
        }
        other => other,
    }
}

pub fn is_interrupt(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        let io = match c.downcast_ref::<dialoguer::Error>() {
            Some(dialoguer::Error::IO(io)) => Some(io),
            _ => c.downcast_ref::<std::io::Error>(),
        };
        io.is_some_and(|io| io.kind() == std::io::ErrorKind::Interrupted)
    })
}

fn run_action_inner(cfg: &mut Config, action: Action, given: Option<Fields>) -> Result<bool> {
    match action {
        Action::Quit => return Ok(false),
        Action::Whoami => commands::whoami(cfg)?,
        Action::UseHere => {
            let current = git::get(None, &["config", "--local", "gg.profile"]).or(cfg.default.clone());
            let Some(n) = pick_profile(cfg, "Use profile for this repository", current.as_deref())? else {
                return Ok(false);
            };
            commands::use_profile(cfg, &n, false)?;
        }
        Action::Default => {
            let Some(n) = pick_profile(cfg, "Default profile for new clones", cfg.default.clone().as_deref())? else {
                return Ok(false);
            };
            commands::set_default(cfg, &n)?;
        }
        Action::Clone => {
            let Some(f) = answers(cfg, given, clone_form)? else {
                return Ok(false);
            };
            let profile = f.chosen("profile");
            let mut args = vec![f.text("repo")];
            let dir = f.typed("dir");
            if !dir.is_empty() {
                args.push(dir);
            }
            if let (_, Some(dir)) = commands::clone_repo(cfg, Some(&profile), &args)?
                && offer_switch(&dir)?
            {
                std::env::set_current_dir(&dir)?;
                SWITCHED.store(true, Ordering::SeqCst);
                println!(
                    "{}",
                    crate::ui::dim("gg now works in this repository; leaving gg opens a shell here.")
                );
            }
        }
        Action::Init => return run_init(cfg, given),
        Action::Status => {
            git::passthrough(&["status"])?;
        }
        Action::Pull => {
            commands::git_passthrough(cfg, &["pull".into()])?;
        }
        Action::Push => {
            let has_upstream = git::get(None, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"]).is_some();
            let args: Vec<String> = if !has_upstream && git::remotes(None).iter().any(|r| r == "origin") {
                ["push", "-u", "origin", "HEAD"].map(String::from).to_vec()
            } else {
                vec!["push".into()]
            };
            commands::git_passthrough(cfg, &args)?;
        }
        Action::Commit => {
            if git::get(None, &["status", "--porcelain"]).is_none() {
                println!("Nothing to commit, working tree clean.");
                return Ok(true);
            }
            git::passthrough(&["status", "--short"])?;
            println!();
            let msg = input("Commit message", "", false)?;
            if confirm("Stage all changes first (git add -A)?", true)? && git::passthrough(&["add", "-A"])? != 0 {
                bail!("git add failed");
            }
            commands::git_passthrough(cfg, &["commit".into(), "-m".into(), msg])?;
        }
        Action::Branch => {
            let current = git::get(None, &["branch", "--show-current"]).unwrap_or_default();
            let mut branches: Vec<String> = git::get(None, &["branch", "--format=%(refname:short)"])
                .map(|s| s.lines().map(String::from).collect())
                .unwrap_or_default();
            let default = branches.iter().position(|b| *b == current).unwrap_or(0);
            branches.push("+ Create new branch".into());
            let Some(i) = select("Switch to branch", &branches, default)? else {
                return Ok(false);
            };
            if i == branches.len() - 1 {
                let name = input("New branch name", "", false)?;
                git::passthrough(&["switch", "-c", &name])?;
            } else if branches[i] == current {
                return Ok(false);
            } else {
                git::passthrough(&["switch", &branches[i]])?;
            }
        }
        Action::Log => {
            git::passthrough(&[
                "--no-pager",
                "log",
                "--oneline",
                "--graph",
                "--decorate",
                "--color=always",
                "-n",
                "25",
            ])?;
        }
        Action::RemoteAdd => {
            let has_origin = git::remotes(None).iter().any(|r| r == "origin");
            let name = input("Remote name", if has_origin { "" } else { "origin" }, false)?;
            let url = input("Repository (owner/repo or URL)", "", false)?;
            let current = git::get(None, &["config", "--local", "gg.profile"]).or(cfg.default.clone());
            let profile = if cfg.profiles.is_empty() {
                None
            } else {
                let Some(p) = pick_profile(cfg, "Via profile", current.as_deref())? else {
                    return Ok(false);
                };
                Some(p)
            };
            commands::remote_add(cfg, profile.as_deref(), &name, &url, false)?;
        }
        Action::RemoteEdit => {
            let Some(r) = pick_remote("Edit remote")? else {
                return Ok(false);
            };
            commands::remote_edit(cfg, None, &r, None, false)?;
        }
        Action::RemoteDelete => {
            let Some(r) = pick_remote("Delete remote")? else {
                return Ok(false);
            };
            if !confirm(&format!("Really delete remote '{r}'?"), false)? {
                return Ok(false);
            }
            commands::remote_delete(&r)?;
        }
        Action::ProfileAdd => {
            let candidates = gh::unimported(cfg);
            let choice = if candidates.is_empty() {
                None
            } else {
                let Some(c) = pick_gh_account("Start from", &candidates, "Enter the details myself")? else {
                    return Ok(false);
                };
                c
            };
            let entered = match choice {
                Some(acc) => profile_from_gh(cfg, acc)?,
                None => profile_form(cfg, ProfileName::Ask(""), Profile::with_defaults(""))?,
            };
            let Some((name, p)) = entered else {
                return Ok(false);
            };
            commands::profile_insert(cfg, &name, p)?;
        }
        Action::ProfileEdit => {
            let Some(n) = pick_profile(cfg, "Edit profile", None)? else {
                return Ok(false);
            };
            commands::profile_edit(cfg, &n, &Default::default())?;
        }
        Action::ProfileRemove => {
            let Some(n) = pick_profile(cfg, "Remove profile", None)? else {
                return Ok(false);
            };
            if !confirm(&format!("Really remove profile '{n}'?"), false)? {
                return Ok(false);
            }
            commands::profile_remove(cfg, &n)?;
        }
        Action::SshTest => {
            commands::ssh_test(cfg, None)?;
        }
        Action::SshKeygen => {
            let Some(n) = pick_profile(cfg, "Generate key for", None)? else {
                return Ok(false);
            };
            let p = cfg.get(&n)?;
            ssh::keygen(p, false)?;
            share_public_key(&n, p)?;
        }
        Action::SshPubkey => {
            let Some(n) = pick_profile(cfg, "Show public key of", None)? else {
                return Ok(false);
            };
            share_public_key(&n, cfg.get(&n)?)?;
        }
        Action::Setup => setup(cfg)?,
        Action::Update => crate::update::self_update(false)?,
    }
    Ok(true)
}

/// A repository name GitHub would accept: letters, digits, '-', '_' and '.' (not '.'/'..').
fn valid_repo_name(s: &str) -> std::result::Result<(), &'static str> {
    if s.is_empty() {
        return Err("repository name must not be empty");
    }
    if s == "." || s == ".." {
        return Err("'.' and '..' are not valid repository names");
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err("use only letters, digits, '-', '_' and '.'");
    }
    Ok(())
}

/// Guided "new repository" flow: create a repo locally and, with `gh`, on the account's host too.
/// Everything is asked on one form first; nothing touches disk until it is submitted, so backing
/// out (to clone instead, say) leaves no trace. Ok(false) means it was cancelled.
fn run_init(cfg: &Config, given: Option<Fields>) -> Result<bool> {
    let Some(f) = answers(cfg, given, init_form)? else {
        return Ok(false);
    };
    let name = f.chosen("profile");
    let p = cfg.get(&name)?.clone();
    let owner = f.text("owner");
    let repo = f.text("repo");
    let branch = f.text("branch");
    let ssh = f.choice("conn") == 0;
    let readme = f.toggle("readme");
    let acc = gh::available().then(|| gh::account_for(&p)).flatten();
    let create_remote = acc.is_some() && !f.is_hidden("create") && f.toggle("create");
    let private = f.choice("vis") == 0;

    let slug = format!("{owner}/{repo}");
    let url = if ssh {
        git::ssh_url(&p, &slug)
    } else {
        git::https_url(&p, &slug)
    };
    let dir = std::env::current_dir()?.join(&repo);
    if dir.exists() && dir.read_dir().is_ok_and(|mut d| d.next().is_some()) {
        bail!("{} already exists and is not empty", dir.display());
    }

    let dir_str = dir.to_string_lossy().to_string();
    git::run(None, &["init", "-b", branch.as_str(), dir_str.as_str()])?;
    git::apply_profile(Some(&dir), &name, &p, cfg)?;
    git::run(Some(&dir), &["remote", "add", "origin", url.as_str()])?;
    let mut committed = false;
    if readme {
        fs::write(dir.join("README.md"), format!("# {repo}\n"))
            .with_context(|| format!("writing {}", dir.join("README.md").display()))?;
        git::run(Some(&dir), &["add", "-A"])?;
        git::run(Some(&dir), &["commit", "-m", "Initial commit"])?;
        committed = true;
    }
    println!(
        "{}",
        crate::ui::ok(format!(
            "Initialized {} as {}",
            dir.display(),
            crate::ui::badge(cfg, &name)
        ))
    );

    if create_remote && let Some(a) = &acc {
        match gh::create_repo(a, &slug, private)? {
            gh::Created::Ok => println!("{}", crate::ui::ok(format!("Created {slug} on {}", a.host))),
            gh::Created::Exists => {
                println!(
                    "{}",
                    crate::ui::warn(format!("{slug} already exists on {}; using it", a.host))
                )
            }
        }
        if committed {
            git::passthrough(&["-C", dir_str.as_str(), "push", "-u", "origin", branch.as_str()])?;
        } else {
            println!("{}", crate::ui::dim("Commit something, then push with `gg push`."));
        }
    } else if !create_remote {
        println!(
            "{}",
            crate::ui::dim(format!("Create {slug} on {}, then push with `gg push`.", p.hostname))
        );
    }

    if offer_switch(&dir)? {
        std::env::set_current_dir(&dir)?;
        SWITCHED.store(true, Ordering::SeqCst);
        println!(
            "{}",
            crate::ui::dim("gg now works in this repository; leaving gg opens a shell here.")
        );
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_profiles() -> Config {
        let mut cfg = Config::default();
        for (n, u) in [("personal", Some("janedoe")), ("work", None)] {
            let mut p = Profile::with_defaults(n);
            p.name = "Jane Doe".into();
            p.email = format!("jane@{n}.example");
            p.username = u.map(String::from);
            cfg.profiles.insert(n.into(), p);
        }
        cfg.default = Some("personal".into());
        cfg
    }

    #[test]
    fn clone_and_init_forms() {
        let cfg = two_profiles();
        let mut clone = clone_form(&cfg).unwrap();
        clone.fields.set_default("dir", "x");
        let shown = form::snapshot(&clone, 90).join("\n");
        assert!(shown.contains("Clone as") && shown.contains("personal · Jane Doe"));

        let init = init_form(&cfg).unwrap();
        let shown = form::snapshot(&init, 90).join("\n");
        assert!(
            shown.contains("Owner") && shown.contains("janedoe"),
            "owner defaults to the username"
        );
        assert!(shown.contains("git@github-personal:janedoe/<name>"));
        assert!(
            !shown.contains("Visibility"),
            "no gh account: nothing to create on GitHub"
        );
        assert_eq!(clone_dir_of("git@github.com:o/my-repo.git"), "my-repo");
        assert_eq!(clone_dir_of("https://github.com/o/r/"), "r");
        assert_eq!(clone_dir_of("o/r"), "r");
    }

    #[test]
    fn repo_name_rules() {
        for ok in ["gg", "my-repo", "my_repo.rs", "v2", "a.b-c_d"] {
            assert!(valid_repo_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".", "..", "my repo", "owner/repo", "a:b", "x/"] {
            assert!(valid_repo_name(bad).is_err(), "{bad}");
        }
    }
}
