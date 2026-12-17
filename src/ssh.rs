use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::config::{Config, Profile, expand_tilde};
use crate::ui;

const BEGIN: &str = "# >>> gg managed hosts (change with `gg profile`, then `gg ssh sync`) >>>";
const END: &str = "# <<< gg managed hosts <<<";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshHost {
    pub alias: String,
    pub hostname: Option<String>,
    pub identity_file: Option<String>,
}

pub fn ssh_dir() -> Result<PathBuf> {
    Ok(crate::config::home_dir()
        .context("cannot determine home directory")?
        .join(".ssh"))
}

pub fn config_file() -> Result<PathBuf> {
    Ok(ssh_dir()?.join("config"))
}

fn split_kv(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let idx = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = line[..idx].to_ascii_lowercase();
    let value = line[idx..]
        .trim_start_matches(|c: char| c.is_whitespace() || c == '=')
        .trim();
    Some((key, value.trim_matches('"').to_string()))
}

/// Lines without the `\n`, keeping any `\r` so files with CRLF endings are written back unchanged.
fn raw_lines(content: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = content.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

fn strip_block(content: &str) -> String {
    let lines = raw_lines(content);
    let mut out = Vec::new();
    let mut inside = false;
    let mut skip_blank = false;
    let last_end = lines.iter().rposition(|l| l.trim() == END);
    for (i, line) in lines.iter().copied().enumerate() {
        // Only a complete block is removed; a stray marker line goes, but the lines after it stay.
        if line.trim() == BEGIN {
            inside = last_end.is_some_and(|e| e > i);
            continue;
        }
        if !inside && line.trim() == END {
            continue;
        }
        if inside {
            if line.trim() == END {
                inside = false;
                skip_blank = true;
            }
            continue;
        }
        if skip_blank && line.trim().is_empty() {
            skip_blank = false;
            continue;
        }
        skip_blank = false;
        out.push(line);
    }
    let mut s = out.join("\n");
    if !s.is_empty() {
        s.push('\n');
    }
    s
}

/// Concrete (non-wildcard) Host entries in an ssh config.
pub fn parse_hosts(content: &str) -> Vec<SshHost> {
    let mut hosts: Vec<SshHost> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    for line in content.lines() {
        let Some((key, value)) = split_kv(line) else { continue };
        match key.as_str() {
            "host" => {
                current.clear();
                for pat in value.split_whitespace() {
                    if pat.contains(['*', '?', '!']) {
                        continue;
                    }
                    if let Some(i) = hosts.iter().position(|h| h.alias == pat) {
                        current.push(i);
                    } else {
                        hosts.push(SshHost {
                            alias: pat.to_string(),
                            hostname: None,
                            identity_file: None,
                        });
                        current.push(hosts.len() - 1);
                    }
                }
            }
            "match" => current.clear(),
            "hostname" | "identityfile" => {
                for &i in &current {
                    let slot = if key == "hostname" {
                        &mut hosts[i].hostname
                    } else {
                        &mut hosts[i].identity_file
                    };
                    slot.get_or_insert_with(|| value.clone());
                }
            }
            _ => {}
        }
    }
    hosts
}

fn render_host(p: &Profile) -> String {
    let key = if p.ssh_key.contains(' ') {
        format!("\"{}\"", p.ssh_key)
    } else {
        p.ssh_key.clone()
    };
    format!(
        "Host {}\n    HostName {}\n    User git\n    IdentityFile {}\n    IdentitiesOnly yes\n",
        p.ssh_alias, p.hostname, key
    )
}

pub struct SyncPlan {
    pub content: String,
    pub added: Vec<String>,
    /// Aliases already defined by the user outside the managed block, with a warning if they differ.
    pub existing: Vec<(String, Option<String>)>,
}

/// Computes the new ssh config: user-written hosts are left untouched; missing
/// aliases go into a managed block placed before the first Host/Match section.
pub fn plan_sync(content: &str, cfg: &Config) -> SyncPlan {
    let base = strip_block(content);
    let hosts = parse_hosts(&base);
    let mut added = Vec::new();
    let mut existing = Vec::new();
    let mut block = String::new();
    for p in cfg.profiles.values() {
        if let Some(h) = hosts.iter().find(|h| h.alias == p.ssh_alias) {
            let mut issues = Vec::new();
            if !h
                .hostname
                .as_deref()
                .unwrap_or(&p.ssh_alias)
                .eq_ignore_ascii_case(&p.hostname)
            {
                issues.push(format!(
                    "HostName is {:?}, profile expects {}",
                    h.hostname.as_deref().unwrap_or("unset"),
                    p.hostname
                ));
            }
            if h.identity_file.as_deref().map(expand_tilde) != Some(p.key_path()) {
                issues.push(format!(
                    "IdentityFile is {:?}, profile expects {}",
                    h.identity_file.as_deref().unwrap_or("unset"),
                    p.ssh_key
                ));
            }
            existing.push((p.ssh_alias.clone(), (!issues.is_empty()).then(|| issues.join("; "))));
            continue;
        }
        if !block.is_empty() {
            block.push('\n');
        }
        block.push_str(&render_host(p));
        added.push(p.ssh_alias.clone());
    }

    let content = if block.is_empty() {
        base
    } else {
        let block = format!("{BEGIN}\n{block}{END}\n");
        let lines = raw_lines(&base);
        let first_section = lines
            .iter()
            .position(|l| split_kv(l).is_some_and(|(k, _)| k == "host" || k == "match"));
        match first_section {
            Some(i) => {
                let mut s = lines[..i].iter().map(|l| format!("{l}\n")).collect::<String>();
                s.push_str(&block);
                s.push('\n');
                s.push_str(&lines[i..].join("\n"));
                s.push('\n');
                s
            }
            None if base.trim().is_empty() => block,
            None => format!("{}\n\n{block}", base.trim_end_matches('\n')),
        }
    };
    SyncPlan {
        content,
        added,
        existing,
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).with_context(|| format!("chmod {}", path.display()))
}
#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> Result<()> {
    Ok(())
}

/// Whether a child exited because the user pressed Ctrl-C.
#[cfg(unix)]
fn interrupted(status: &std::process::ExitStatus) -> bool {
    std::os::unix::process::ExitStatusExt::signal(status) == Some(libc::SIGINT)
}
#[cfg(windows)]
fn interrupted(status: &std::process::ExitStatus) -> bool {
    const STATUS_CONTROL_C_EXIT: u32 = 0xC000_013A;
    status.code().is_some_and(|c| c as u32 == STATUS_CONTROL_C_EXIT)
}

pub fn ensure_ssh_dir() -> Result<PathBuf> {
    let dir = ssh_dir()?;
    if !dir.exists() {
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        set_mode(&dir, 0o700)?;
    }
    Ok(dir)
}

/// Writes missing Host aliases for all profiles into ~/.ssh/config (backing it up first),
/// reporting every alias.
pub fn sync(cfg: &Config) -> Result<()> {
    write_sync(cfg, true, false)
}

/// Brings ~/.ssh/config in line with the profiles without asking. Runs on every `gg` start and
/// after profile changes; it writes (and reports, on stderr) only when something is missing or
/// stale. `report_existing` also lists aliases you defined yourself, with any mismatch.
/// Failures are warnings: an unwritable ~/.ssh must not break unrelated commands.
pub fn auto_sync(cfg: &Config, report_existing: bool) {
    if let Err(e) = write_sync(cfg, report_existing, false) {
        eprintln!("{}", ui::warn(format!("could not update the SSH config: {e:#}")));
    }
}

/// [`auto_sync`] after `gg profile remove`, which may remove the last profile on purpose: then
/// its managed host goes too, where an empty config otherwise leaves ~/.ssh/config alone.
pub fn sync_after_remove(cfg: &Config) {
    if let Err(e) = write_sync(cfg, false, true) {
        eprintln!("{}", ui::warn(format!("could not update the SSH config: {e:#}")));
    }
}

/// `allow_empty`: a config without profiles may remove every managed host. Otherwise it leaves
/// ~/.ssh/config as it is: such a config is more likely the wrong file (a `GG_CONFIG` pointing
/// elsewhere, a fresh machine) than a wish to drop the hosts of profiles it has never seen.
fn write_sync(cfg: &Config, verbose: bool, allow_empty: bool) -> Result<()> {
    let path = config_file()?;
    let old = match fs::read_to_string(&path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let plan = plan_sync(old.as_deref().unwrap_or(""), cfg);
    if !verbose && plan.content == old.as_deref().unwrap_or("") {
        return Ok(());
    }
    if cfg.profiles.is_empty() && !allow_empty {
        if plan.content != old.as_deref().unwrap_or("") {
            let config =
                crate::config::config_path().map_or_else(|_| "the config file".into(), |p| p.display().to_string());
            eprintln!(
                "{}",
                ui::warn(format!(
                    "left gg's hosts in {} alone: {config} has no profiles (is GG_CONFIG pointing at the right file?)",
                    path.display()
                ))
            );
        }
        return Ok(());
    }
    ensure_ssh_dir()?;
    let existed = old.is_some();
    let old = old.unwrap_or_default();
    for (alias, issue) in plan.existing.iter().filter(|_| verbose) {
        match issue {
            None => eprintln!(
                "{}",
                ui::ok(format!("{alias}: already configured in {}", path.display()))
            ),
            Some(i) => eprintln!(
                "! {alias}: defined by you in {} but {i}. Edit it manually.",
                path.display()
            ),
        }
    }
    if plan.content == old {
        eprintln!("{}", ui::ok("SSH config is up to date."));
        return Ok(());
    }
    if existed {
        let backup = path.with_file_name("config.gg-backup");
        fs::copy(&path, &backup).with_context(|| format!("backing up to {}", backup.display()))?;
        eprintln!(
            "{}",
            ui::dim(format!("Backed up {} to {}", path.display(), backup.display()))
        );
    }
    fs::write(&path, &plan.content).with_context(|| format!("writing {}", path.display()))?;
    if !existed {
        set_mode(&path, 0o600)?;
    }
    for alias in &plan.added {
        eprintln!(
            "{} {alias}: added to {}",
            console::style("+").green().bold(),
            path.display()
        );
    }
    if plan.added.is_empty() {
        eprintln!("Removed stale gg-managed entries from {}", path.display());
    }
    Ok(())
}

pub fn detect_hosts() -> Vec<SshHost> {
    let Ok(path) = config_file() else { return Vec::new() };
    let content = fs::read_to_string(path).unwrap_or_default();
    parse_hosts(&content)
        .into_iter()
        .filter(|h| h.hostname.is_some() && h.identity_file.is_some())
        .collect()
}

/// A key pair already in `~/.ssh` (a private key with its `.pub` beside it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalKey {
    /// The private key, as a profile's `ssh_key` would name it (`~/.ssh/<file>`).
    pub path: String,
    /// `ed25519`, `rsa`, ...
    pub kind: String,
    /// The key itself (the base64 part of the `.pub` line), to compare with an account's keys.
    pub blob: String,
    pub comment: String,
    /// A `Host` in `~/.ssh/config` that already uses it.
    pub host: Option<String>,
}

/// How well a key fits a profile, weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyMatch {
    None,
    /// The file name or comment holds the account username.
    Username,
    /// The comment is (or holds) the profile's email, as `ssh-keygen -C` writes it.
    Email,
    /// The account on the host lists this key.
    Registered,
}

impl LocalKey {
    pub fn matches(&self, email: &str, username: Option<&str>, registered: &[String]) -> KeyMatch {
        let comment = self.comment.to_lowercase();
        if registered.contains(&self.blob) {
            return KeyMatch::Registered;
        }
        let email = email.trim().to_lowercase();
        if email.contains('@') && comment.contains(&email) {
            return KeyMatch::Email;
        }
        let file = self.path.rsplit(['/', '\\']).next().unwrap_or("").to_lowercase();
        if let Some(u) = username.map(|u| u.trim().to_lowercase()).filter(|u| u.len() >= 3)
            && (file.contains(&u) || comment.contains(&u))
        {
            return KeyMatch::Username;
        }
        KeyMatch::None
    }

    /// One line for a list: path, type, comment, and why it fits.
    pub fn label(&self, m: KeyMatch, username: Option<&str>, host: &str) -> String {
        let mut parts = vec![self.path.clone(), self.kind.clone()];
        if !self.comment.is_empty() {
            parts.push(self.comment.clone());
        }
        let g = ui::glyphs();
        match m {
            KeyMatch::Registered => parts.push(format!("{} on {host} as @{}", g.check, username.unwrap_or_default())),
            KeyMatch::Email => parts.push(format!("{} matches email", g.check)),
            KeyMatch::Username => parts.push(format!("{} matches @{}", g.check, username.unwrap_or_default())),
            KeyMatch::None => {}
        }
        if let Some(h) = &self.host {
            parts.push(format!("used by Host {h}"));
        }
        parts.join(" · ")
    }
}

/// Key pairs in `~/.ssh` that no profile uses yet, best-known names first.
pub fn unused_keys(cfg: &Config) -> Vec<LocalKey> {
    let Ok(dir) = ssh_dir() else { return Vec::new() };
    let used: Vec<PathBuf> = cfg.profiles.values().map(Profile::key_path).collect();
    let hosts = fs::read_to_string(dir.join("config"))
        .map(|c| parse_hosts(&c))
        .unwrap_or_default();
    scan_keys(&dir, "~/.ssh", &used, &hosts)
}

/// The key pairs in `dir`, named `<prefix>/<file>`, leaving out those at `used` paths.
pub fn scan_keys(dir: &Path, prefix: &str, used: &[PathBuf], hosts: &[SshHost]) -> Vec<LocalKey> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut keys: Vec<LocalKey> = entries
        .filter_map(|e| {
            let path = e.ok()?.path();
            let file = path.file_name()?.to_str()?;
            let private = file.strip_suffix(".pub").filter(|p| !p.ends_with("-cert"))?;
            let private_path = dir.join(private);
            if !private_path.is_file() || used.contains(&private_path) {
                return None;
            }
            let line = fs::read_to_string(&path).ok()?;
            let mut it = line.split_whitespace();
            let kind = it.next()?;
            let blob = it.next()?;
            if !kind.starts_with("ssh-") && !kind.starts_with("ecdsa-") && !kind.starts_with("sk-") {
                return None;
            }
            let shown = format!("{prefix}/{private}");
            let host = hosts
                .iter()
                .find(|h| {
                    h.identity_file
                        .as_deref()
                        .is_some_and(|f| expand_tilde(f) == private_path || f == shown)
                })
                .map(|h| h.alias.clone());
            Some(LocalKey {
                path: shown,
                kind: kind.trim_start_matches("ssh-").to_string(),
                blob: blob.to_string(),
                comment: it.collect::<Vec<_>>().join(" "),
                host,
            })
        })
        .collect();
    keys.sort_by(|a, b| a.path.cmp(&b.path));
    keys
}

/// Whether the host publishes each account's keys at `https://<host>/<user>.keys`.
pub fn lists_keys(host: &str) -> bool {
    matches!(host.to_ascii_lowercase().as_str(), "github.com" | "gitlab.com")
}

/// The keys an account lists publicly (`https://<host>/<user>.keys`, on github.com and
/// gitlab.com), as base64 blobs. `None` when the host has no such list or it can't be read.
pub fn registered_keys(host: &str, user: &str) -> Option<Vec<String>> {
    let host = host.to_ascii_lowercase();
    if !lists_keys(&host)
        || user.is_empty()
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return None;
    }
    let out = Command::new("curl")
        .args(["--proto", "=https", "--tlsv1.2", "-fsSL", "--max-time", "8"])
        .arg(format!("https://{host}/{user}.keys"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
            .collect(),
    )
}

pub fn keygen(profile: &Profile, no_passphrase: bool) -> Result<()> {
    let key = profile.key_path();
    if key.exists() {
        bail!("{} already exists; refusing to overwrite it", key.display());
    }
    if let Some(dir) = key.parent().filter(|d| !d.as_os_str().is_empty())
        && !dir.exists()
    {
        fs::create_dir_all(dir)?;
        set_mode(dir, 0o700)?;
    }
    let mut cmd = Command::new("ssh-keygen");
    cmd.args(["-t", "ed25519", "-C", &profile.email, "-f"]).arg(&key);
    if no_passphrase {
        cmd.args(["-N", ""]);
    }
    let status = cmd.status().context("failed to run ssh-keygen")?;
    if interrupted(&status) {
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "ssh-keygen interrupted").into());
    }
    if !status.success() {
        bail!("ssh-keygen failed");
    }
    Ok(())
}

pub fn public_key_path(profile: &Profile) -> PathBuf {
    let mut p = profile.key_path().into_os_string();
    p.push(".pub");
    PathBuf::from(p)
}

/// Prints the public key and where to add it.
pub fn print_public_key(profile: &Profile) -> Result<()> {
    show_public_key(profile)?;
    print_key_hint(profile);
    Ok(())
}

pub fn show_public_key(profile: &Profile) -> Result<()> {
    let pub_path = public_key_path(profile);
    let key = fs::read_to_string(&pub_path).with_context(|| format!("reading {}", pub_path.display()))?;
    println!(
        "\n{}\n\n{}",
        ui::heading(&format!("Public key ({})", pub_path.display())),
        ui::bold(key.trim())
    );
    Ok(())
}

pub fn print_key_hint(profile: &Profile) {
    if profile.hostname.eq_ignore_ascii_case("github.com") {
        println!(
            "\nAdd it to the {} account at https://github.com/settings/ssh/new",
            profile.username.as_deref().unwrap_or("matching")
        );
    } else {
        println!("\nAdd it to your account's SSH keys on {}.", profile.hostname);
    }
}

/// Runs `ssh -T git@<alias>` and reports which account authenticated.
pub fn test(profile: &Profile) -> Result<bool> {
    let out = Command::new("ssh")
        .args(["-T", "-o", "ConnectTimeout=10", &format!("git@{}", profile.ssh_alias)])
        .stdin(Stdio::inherit())
        .output()
        .context("failed to run ssh")?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = text.trim();
    let ok = out.status.success()
        || [
            "successfully authenticated",
            "Welcome to GitLab",
            "authenticated via",
            "logged in as",
        ]
        .iter()
        .any(|m| text.contains(m));
    let account = text
        .strip_prefix("Hi ")
        .and_then(|r| r.split_once('!'))
        .map(|(u, _)| u.to_string())
        .or_else(|| {
            text.split_once("@")
                .and_then(|(_, r)| r.split_once('!'))
                .map(|(u, _)| u.to_string())
        });
    if !ok {
        eprintln!("{}", ui::fail(format!("{}: {}", profile.ssh_alias, text)));
        return Ok(false);
    }
    match (&profile.username, &account) {
        (Some(want), Some(got)) if !want.eq_ignore_ascii_case(got) => {
            eprintln!(
                "! {}: authenticated as '{got}', but profile expects '{want}'",
                profile.ssh_alias
            );
            Ok(false)
        }
        (_, Some(got)) => {
            println!(
                "{}",
                ui::ok(format!("{}: authenticated as {}", profile.ssh_alias, ui::bold(got)))
            );
            Ok(true)
        }
        _ => {
            println!("{}", ui::ok(format!("{}: {}", profile.ssh_alias, text)));
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        let mut c = Config::default();
        for n in ["personal", "work"] {
            let mut p = Profile::with_defaults(n);
            p.ssh_key = format!("~/.ssh/github_{n}");
            c.profiles.insert(n.into(), p);
        }
        c
    }

    const USER_CONFIG: &str = "Host github-personal\n    HostName github.com\n    User git\n    IdentityFile ~/.ssh/github_personal\n    IdentitiesOnly yes\n";

    #[test]
    fn parses_hosts() {
        let hosts = parse_hosts(
            "Host *\n  ForwardAgent no\nHost a b\n  HostName=github.com\n  IdentityFile \"~/.ssh/k\"\nMatch all\n  HostName x\n",
        );
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[1].alias, "b");
        assert_eq!(hosts[1].hostname.as_deref(), Some("github.com"));
        assert_eq!(hosts[1].identity_file.as_deref(), Some("~/.ssh/k"));
    }

    #[test]
    fn sync_keeps_user_entries_and_is_idempotent() {
        let c = cfg();
        let content = format!("ServerAliveInterval 60\n\n{USER_CONFIG}");
        let plan = plan_sync(&content, &c);
        assert_eq!(plan.added, vec!["github-work"]);
        assert_eq!(plan.existing.len(), 1);
        assert!(plan.existing[0].1.is_none());
        assert!(plan.content.starts_with("ServerAliveInterval 60\n\n# >>> gg managed"));
        assert!(plan.content.contains(USER_CONFIG));
        assert_eq!(plan.content.matches("Host github-personal").count(), 1);
        assert_eq!(plan_sync(&plan.content, &c).content, plan.content);

        let mut fewer = cfg();
        fewer.profiles.remove("work");
        assert_eq!(plan_sync(&plan.content, &fewer).content, content);
    }

    #[test]
    fn sync_keeps_crlf_and_unterminated_markers() {
        let c = cfg();
        let crlf = "ServerAliveInterval 60\r\n\r\nHost other\r\n    HostName example.com\r\n";
        let plan = plan_sync(crlf, &c);
        assert!(plan.content.contains("ServerAliveInterval 60\r\n"));
        assert!(plan.content.ends_with("HostName example.com\r\n"));
        assert_eq!(plan_sync(&plan.content, &c).content, plan.content);

        let broken = format!("{BEGIN}\nHost mine\n    HostName example.com\n");
        let plan = plan_sync(&broken, &c);
        assert!(plan.content.contains("Host mine\n    HostName example.com\n"));
        assert_eq!(plan_sync(&plan.content, &c).content, plan.content);
    }

    #[test]
    fn finds_unused_keys_and_matches_them() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let write = |name: &str, s: &str| fs::write(d.join(name), s).unwrap();
        write("id_work", "private");
        write("id_work.pub", "ssh-ed25519 AAAAwork jane@corp.com\n");
        write("github_janedoe", "private");
        write("github_janedoe.pub", "ssh-rsa AAAArsa laptop\n");
        write("used", "private");
        write("used.pub", "ssh-ed25519 AAAAused x@y.z\n");
        write("orphan.pub", "ssh-ed25519 AAAAorphan\n");
        write("id_work-cert.pub", "ssh-ed25519-cert-v01@openssh.com AAAAcert\n");
        write("known_hosts", "github.com ssh-ed25519 AAAA\n");
        let hosts = parse_hosts("Host github-work\n  HostName github.com\n  IdentityFile ~/.ssh/id_work\n");

        let keys = scan_keys(d, "~/.ssh", &[d.join("used")], &hosts);
        let paths: Vec<&str> = keys.iter().map(|k| k.path.as_str()).collect();
        assert_eq!(paths, ["~/.ssh/github_janedoe", "~/.ssh/id_work"]);
        let (rsa, work) = (&keys[0], &keys[1]);
        assert_eq!(work.kind, "ed25519");
        assert_eq!(work.comment, "jane@corp.com");
        assert_eq!(work.host.as_deref(), Some("github-work"));

        assert_eq!(work.matches("Jane@Corp.com", None, &[]), KeyMatch::Email);
        assert_eq!(work.matches("other@x.io", Some("JaneDoe"), &[]), KeyMatch::None);
        assert_eq!(rsa.matches("other@x.io", Some("JaneDoe"), &[]), KeyMatch::Username);
        assert_eq!(
            rsa.matches("", Some("jd"), &[]),
            KeyMatch::None,
            "too short to be telling"
        );
        assert_eq!(rsa.matches("", None, &["AAAArsa".to_string()]), KeyMatch::Registered);
        assert!(
            work.label(KeyMatch::Email, None, "github.com")
                .contains("matches email")
        );
        assert!(
            work.label(KeyMatch::None, None, "github.com")
                .contains("used by Host github-work")
        );
    }

    #[test]
    fn sync_empty_and_mismatch() {
        let c = cfg();
        let plan = plan_sync("", &c);
        assert_eq!(plan.added.len(), 2);
        assert!(plan.content.starts_with(BEGIN));
        assert_eq!(parse_hosts(&plan.content).len(), 2);

        let plan = plan_sync(&USER_CONFIG.replace("github_personal", "other"), &c);
        assert!(plan.existing[0].1.as_deref().unwrap().contains("IdentityFile"));
    }
}
