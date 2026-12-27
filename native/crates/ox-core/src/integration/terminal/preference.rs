// SPDX-License-Identifier: AGPL-3.0-only
//! The terminal the desktop is configured to use (OPEN-019), as Dolphin
//! follows KDE's configured terminal.
//!
//! Two settings name one: the `xdg-terminals.list` files of
//! `xdg-terminal-exec` (a desktop's own list, such as
//! `gnome-xdg-terminals.list`, before the shared one, in the user's
//! configuration folder before the system's), and GNOME's
//! `org.gnome.desktop.default-applications.terminal` `exec` key when the
//! user set it. Only a terminal the app knows is taken, and
//! [`super::find_terminal`] still looks for it in the system folders only.

use std::fs;
use std::path::{Path, PathBuf};

use gio::prelude::*;
use rustix::fs::Access;

use super::emulator::SYSTEM_PATH;
use super::TerminalKind;

/// The file `xdg-terminal-exec` reads the preferred terminals from.
const TERMINALS_LIST: &str = "xdg-terminals.list";

/// GNOME's terminal setting.
const GNOME_TERMINAL_SCHEMA: &str = "org.gnome.desktop.default-applications.terminal";

/// The largest list or `.desktop` file read; a real one is tiny.
const LIST_SIZE_LIMIT: u64 = 64 * 1024;

/// A terminal resolved from desktop configuration: either one of the built-in
/// [`TerminalKind`] emulators or a custom executable referenced by a `.desktop`
/// entry in `xdg-terminals.list` / GNOME settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferredTerminal {
    /// A built-in terminal with known CLI flags.
    Known(TerminalKind),
    /// A custom terminal executable that inherits its working directory.
    Custom(PathBuf),
}

/// Where the desktop's terminal settings are read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopTerminalConfig {
    /// The configuration folders, the user's first.
    pub config_dirs: Vec<PathBuf>,
    /// The desktops of `XDG_CURRENT_DESKTOP`, such as `zorin` and `gnome`.
    pub desktops: Vec<String>,
}

impl DesktopTerminalConfig {
    /// The configuration of this session.
    pub fn of_session() -> Self {
        let mut config_dirs = vec![glib::user_config_dir()];
        config_dirs.extend(glib::system_config_dirs());
        let desktops = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        Self {
            config_dirs,
            desktops: desktops
                .split(':')
                .filter(|desktop| !desktop.is_empty())
                .map(str::to_lowercase)
                .collect(),
        }
    }
}

/// The terminal the desktop is configured to use, supporting both built-in
/// terminals and custom terminal `.desktop` entries listed in
/// `xdg-terminals.list` (e.g. `term.desktop`, `ghostty.desktop`,
/// `alacritty.desktop`) or GNOME's terminal setting.
pub fn preferred_terminal(config: &DesktopTerminalConfig) -> Option<PreferredTerminal> {
    let app_dirs = xdg_application_dirs();
    preferred_terminal_with_apps(config, &app_dirs).or_else(gnome_preferred_terminal)
}

/// Resolves the first usable terminal (known or custom `.desktop` entry) from
/// `xdg-terminals.list` using `app_dirs` to look up `.desktop` files.
fn preferred_terminal_with_apps(
    config: &DesktopTerminalConfig,
    app_dirs: &[PathBuf],
) -> Option<PreferredTerminal> {
    let names: Vec<String> = config
        .desktops
        .iter()
        .map(|desktop| format!("{desktop}-{TERMINALS_LIST}"))
        .chain(std::iter::once(TERMINALS_LIST.to_owned()))
        .collect();
    config
        .config_dirs
        .iter()
        .flat_map(|folder| names.iter().map(move |name| folder.join(name)))
        .find_map(|path| {
            read_list(&path)?.iter().find_map(|entry| {
                if let Some(kind) = kind_of_desktop_entry(entry) {
                    return Some(PreferredTerminal::Known(kind));
                }
                resolve_custom_desktop_entry(entry, app_dirs).map(PreferredTerminal::Custom)
            })
        })
}

/// Standard XDG `applications/` directories, user first.
fn xdg_application_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![glib::user_data_dir().join("applications")];
    dirs.extend(
        glib::system_data_dirs()
            .into_iter()
            .map(|dir| dir.join("applications")),
    );
    dirs
}

/// Looks up `entry` (e.g. `term.desktop`) in `app_dirs`, extracts its `Exec=`
/// program, and verifies that it points to an executable file.
fn resolve_custom_desktop_entry(entry: &str, app_dirs: &[PathBuf]) -> Option<PathBuf> {
    if entry.contains('/') || entry.contains("..") {
        return None;
    }
    let file_name = if entry.ends_with(".desktop") {
        entry.to_owned()
    } else {
        format!("{entry}.desktop")
    };
    for dir in app_dirs {
        let desktop_path = dir.join(&file_name);
        let Ok(metadata) = fs::metadata(&desktop_path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() > LIST_SIZE_LIMIT {
            continue;
        }
        let Ok(text) = fs::read_to_string(&desktop_path) else {
            continue;
        };
        if let Some(exec) = parse_desktop_exec(&text) {
            if let Some(resolved) = resolve_terminal_executable(&exec) {
                return Some(resolved);
            }
        }
    }
    None
}

/// Extracts the program token from the `Exec=` key inside `[Desktop Entry]`.
fn parse_desktop_exec(text: &str) -> Option<String> {
    let mut in_desktop_entry = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        let Some(value) = line.strip_prefix("Exec=") else {
            continue;
        };
        let value = value.trim();
        if let Some(rest) = value.strip_prefix('"') {
            let end = rest.find('"')?;
            return Some(rest[..end].to_owned());
        }
        if let Some(rest) = value.strip_prefix('\'') {
            let end = rest.find('\'')?;
            return Some(rest[..end].to_owned());
        }
        let token = value.split_whitespace().next()?;
        if !token.is_empty() {
            return Some(token.to_owned());
        }
    }
    None
}

/// Verifies `program` as an executable path: accepts an absolute path or a
/// bare program name found in `~/.local/bin` or [`SYSTEM_PATH`].
fn resolve_terminal_executable(program: &str) -> Option<PathBuf> {
    let candidate = Path::new(program);
    if candidate.is_absolute() {
        return is_executable_file(candidate).then(|| candidate.to_owned());
    }
    if program.contains('/') {
        return None;
    }
    if let Some(home) = std::env::var_os("HOME") {
        let local = PathBuf::from(home).join(".local/bin").join(program);
        if is_executable_file(&local) {
            return Some(local);
        }
    }
    SYSTEM_PATH
        .iter()
        .map(|folder| Path::new(folder).join(program))
        .find(|path| is_executable_file(path))
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file()) && rustix::fs::access(path, Access::EXEC_OK).is_ok()
}

/// GNOME's `exec` terminal key, supporting both built-in and custom terminals
/// (ignoring `xdg-terminal-exec` since `xdg-terminals.list` is already read).
fn gnome_preferred_terminal() -> Option<PreferredTerminal> {
    let schema = gio::SettingsSchemaSource::default()?.lookup(GNOME_TERMINAL_SCHEMA, true)?;
    if !schema.has_key("exec") {
        return None;
    }
    let settings = gio::Settings::new(GNOME_TERMINAL_SCHEMA);
    let program = settings.user_value("exec")?.get::<String>()?;
    let name = Path::new(&program).file_name()?.to_str()?;
    if name == "xdg-terminal-exec" {
        return None;
    }
    if let Some(kind) = TerminalKind::from_program_name(name) {
        return Some(PreferredTerminal::Known(kind));
    }
    resolve_terminal_executable(&program).map(PreferredTerminal::Custom)
}

/// The first known terminal of the first `xdg-terminals.list` that names
/// one; a list naming only other terminals leaves the choice to the next.
#[cfg(test)]
fn listed_terminal(config: &DesktopTerminalConfig) -> Option<TerminalKind> {
    let names = config
        .desktops
        .iter()
        .map(|desktop| format!("{desktop}-{TERMINALS_LIST}"))
        .chain(std::iter::once(TERMINALS_LIST.to_owned()));
    let names: Vec<String> = names.collect();
    config
        .config_dirs
        .iter()
        .flat_map(|folder| names.iter().map(move |name| folder.join(name)))
        .find_map(|path| {
            read_list(&path)?
                .iter()
                .find_map(|entry| kind_of_desktop_entry(entry))
        })
}

/// The entries of the list at `path`, or `None` when there is none.
fn read_list(path: &Path) -> Option<Vec<String>> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > LIST_SIZE_LIMIT {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let entries = text
        .lines()
        .map(str::trim)
        // A leading + or - marks an entry as added or excluded; `:` starts
        // an action, such as `org.gnome.Terminal.desktop:new-window`.
        .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with('-'))
        .map(|line| line.trim_start_matches('+'))
        .map(|line| line.split(':').next().unwrap_or(line).to_owned());
    Some(entries.collect())
}

/// The terminal a desktop entry ID names, such as
/// `org.gnome.Terminal.desktop`.
fn kind_of_desktop_entry(entry: &str) -> Option<TerminalKind> {
    let id = entry.strip_suffix(".desktop").unwrap_or(entry);
    match id {
        "org.gnome.Terminal" | "gnome-terminal" => Some(TerminalKind::GnomeTerminal),
        "org.gnome.Console" | "kgx" => Some(TerminalKind::Console),
        "xfce4-terminal" | "org.xfce.terminal" => Some(TerminalKind::XfceTerminal),
        "org.kde.konsole" | "konsole" => Some(TerminalKind::Konsole),
        "kitty" => Some(TerminalKind::Kitty),
        "xterm" | "debian-xterm" => Some(TerminalKind::XTerm),
        "uxterm" | "debian-uxterm" => Some(TerminalKind::UXTerm),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(folder: &Path, desktops: &[&str]) -> DesktopTerminalConfig {
        DesktopTerminalConfig {
            config_dirs: vec![folder.join("user"), folder.join("system")],
            desktops: desktops.iter().map(|desktop| (*desktop).to_owned()).collect(),
        }
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().expect("a folder")).expect("folder");
        fs::write(path, text).expect("list");
    }

    /// parity: OPEN-019
    #[test]
    fn the_desktops_own_list_then_the_shared_one_names_the_terminal() {
        let folder = tempfile::tempdir().expect("a temporary folder");
        write(
            &folder.path().join("system/xdg-terminals.list"),
            "# shared\norg.gnome.Terminal.desktop\n",
        );
        write(
            &folder.path().join("user/gnome-xdg-terminals.list"),
            "-org.kde.konsole.desktop\nalacritty.desktop\n+org.gnome.Console.desktop:new-window\n",
        );

        let gnome = config(folder.path(), &["zorin", "gnome"]);
        let other = config(folder.path(), &["kde"]);

        assert_eq!(listed_terminal(&gnome), Some(TerminalKind::Console));
        assert_eq!(listed_terminal(&other), Some(TerminalKind::GnomeTerminal));
        assert_eq!(listed_terminal(&config(&folder.path().join("none"), &[])), None);

        write(
            &folder.path().join("user/xdg-terminals.list"),
            "alacritty.desktop\n",
        );
        assert_eq!(
            listed_terminal(&other),
            Some(TerminalKind::GnomeTerminal),
            "a list of unknown terminals leaves the choice to the next"
        );

        write(&folder.path().join("user/xdg-terminals.list"), "kitty.desktop\n");
        assert_eq!(listed_terminal(&other), Some(TerminalKind::Kitty));
    }

    #[test]
    fn custom_desktop_entry_in_xdg_terminals_list_resolves_its_executable() {
        use std::os::unix::fs::PermissionsExt;

        let folder = tempfile::tempdir().expect("a temporary folder");
        let bin = folder.path().join("bin/term");
        write(&bin, "#!/bin/sh\n");
        let mut perms = fs::metadata(&bin).expect("bin meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&bin, perms).expect("chmod");

        let apps_dir = folder.path().join("applications");
        write(
            &apps_dir.join("term.desktop"),
            &format!("[Desktop Entry]\nType=Application\nExec=\"{}\"\n", bin.display()),
        );
        write(&folder.path().join("user/xdg-terminals.list"), "term.desktop\n");

        let cfg = config(folder.path(), &["gnome"]);
        assert_eq!(
            preferred_terminal_with_apps(&cfg, &[apps_dir]),
            Some(PreferredTerminal::Custom(bin))
        );
    }
}
