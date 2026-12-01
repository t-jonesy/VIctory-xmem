//! The settings of the in-game menu (`VICTORY_MENU=1`, F1): the ones the
//! README lists for `run.conf`. The menu edits a file of `NAME=value` lines
//! (`VICTORY_MENU_FILE`, `local/menu.conf` under `run.sh`) that `run.sh`
//! sources after `run.conf`; every setting takes effect at the next start.

use std::path::Path;

/// One setting, from `run.conf.default`: a `run.conf` variable, what it does,
/// the values the menu cycles through (besides "not set") and what applies
/// when nothing sets it.
#[derive(Clone, Debug, PartialEq)]
pub struct Setting {
    pub name: String,
    pub help: String,
    pub choices: Vec<String>,
    pub default: String,
}

/// The settings in the text of `run.conf.default`: comment lines above a
/// `NAME=default` line describe it, and `# choices: a|b|c` lists its values
/// (else `0|1`). Anything that isn't a plain variable name is skipped.
pub fn parse_defs(text: &str) -> Vec<Setting> {
    let mut out = Vec::new();
    let (mut help, mut choices): (Vec<&str>, Option<Vec<String>>) = (Vec::new(), None);
    for line in text.lines().map(str::trim) {
        if let Some(c) = line.strip_prefix('#') {
            let c = c.trim();
            if let Some(list) = c.strip_prefix("choices:") {
                choices = Some(list.split('|').map(|v| v.trim().to_owned()).collect());
            } else if !c.is_empty() {
                help.push(c);
            }
        } else if let Some((name, default)) = line.split_once('=') {
            let plain = |s: &str, extra: &str| {
                s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
            };
            if !name.is_empty() && plain(name, "_") && plain(default, "-_.") {
                out.push(Setting {
                    name: name.to_owned(),
                    help: help.join(" "),
                    choices: choices
                        .take()
                        .unwrap_or_else(|| vec!["0".into(), "1".into()]),
                    default: default.to_owned(),
                });
            }
            help.clear();
            choices = None;
        } else {
            help.clear();
            choices = None;
        }
    }
    out
}

/// The rows below the settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    /// Save, close the game and start it again.
    Restart,
    /// Save and close the game.
    Quit,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Restart => "Save and restart game",
            Action::Quit => "Quit game",
        }
    }

    pub fn help(self) -> &'static str {
        match self {
            Action::Restart => "Enter: closes the game and starts it again with the settings.",
            Action::Quit => "Enter: closes the game. The settings are already saved.",
        }
    }
}

/// The file whose presence at exit asks `run.sh` to start the game again,
/// next to the menu's own file.
pub fn restart_flag(menu_file: &Path) -> std::path::PathBuf {
    menu_file.with_file_name("restart")
}

/// The file the game lists the settings it turned off in, next to the
/// menu's own file: `NAME=reason` lines, rewritten at every start.
pub fn attention_file(menu_file: &Path) -> std::path::PathBuf {
    menu_file.with_file_name("attention")
}

fn menu_file() -> Option<std::path::PathBuf> {
    std::env::var_os("VICTORY_MENU_FILE").map(Into::into)
}

/// Forgets the settings turned off by an earlier start.
pub fn clear_attention() {
    if let Some(file) = menu_file() {
        let _ = std::fs::remove_file(attention_file(&file));
    }
}

/// The game turned `name` off for this run (`reason`) instead of failing:
/// said on the console, and listed for the menu to mark.
pub fn needs_attention(name: &str, reason: &str) {
    eprintln!("VIctory: {name} is off: {reason}");
    let Some(file) = menu_file() else { return };
    let line = format!("{name}={}\n", reason.replace(['\n', '\r'], " "));
    let path = attention_file(&file);
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    text.push_str(&line);
    let _ = std::fs::write(path, text);
}

/// What `needs_attention` listed: (name, reason).
pub fn read_attention(path: &Path) -> Vec<(String, String)> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(n, r)| (n.to_owned(), r.to_owned()))
        .collect()
}

static OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the menu is open: the title gets no keyboard or mouse input then.
pub fn is_open() -> bool {
    OPEN.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_open(open: bool) {
    OPEN.store(open, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the menu is enabled (`VICTORY_MENU=1`; off by default). Read
/// once: it is asked every present.
pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_MENU").is_ok_and(|v| v.trim() == "1"))
}

/// The menu's state: a value (or none) for each setting, and the selected
/// row.
///
/// A setting's value is the menu's own (from its file, or changed in the
/// menu) or else the one the game was started with (`run.conf` or the
/// command line), shown but never written: the file holds only what was set
/// in the menu, so `run.conf` keeps working for everything else.
pub struct Menu {
    pub settings: Vec<Setting>,
    /// The menu's own values: `Some` for a row its file holds or the menu
    /// changed (`Some(None)`: "not set" chosen in the menu).
    own: Vec<Option<Option<String>>>,
    /// What the game was started with, for rows the menu doesn't hold.
    inherited: Vec<Option<String>>,
    /// Settings the game turned off at this start, and why.
    pub attention: Vec<(String, String)>,
    pub selected: usize,
}

impl Menu {
    /// The values in `conf` (`NAME=value` lines), else those the process was
    /// started with; none: the setting's default applies.
    pub fn new(settings: Vec<Setting>, conf: &str, env: impl Fn(&str) -> Option<String>) -> Menu {
        let parsed = parse(&settings, conf);
        let own = settings
            .iter()
            .map(|s| {
                parsed
                    .iter()
                    .find(|(n, _)| *n == s.name)
                    .map(|(_, v)| Some(v.clone()))
            })
            .collect();
        let inherited = settings
            .iter()
            .map(|s| env(&s.name).filter(|v| !v.is_empty()))
            .collect();
        Menu {
            settings,
            own,
            inherited,
            attention: Vec::new(),
            selected: 0,
        }
    }

    /// `defs`: the text of `run.conf.default`; `file`: the menu's own file.
    pub fn load(defs: &Path, file: &Path) -> Menu {
        let defs = std::fs::read_to_string(defs).unwrap_or_default();
        let conf = std::fs::read_to_string(file).unwrap_or_default();
        let mut menu = Menu::new(parse_defs(&defs), &conf, |n| std::env::var(n).ok());
        menu.attention = read_attention(&attention_file(file));
        menu
    }

    /// Why the game turned `row`'s setting off at this start, if it did.
    pub fn attention_for(&self, row: usize) -> Option<&str> {
        let name = &self.settings.get(row)?.name;
        self.attention
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, r)| r.as_str())
    }

    /// The rows: each setting, then the actions.
    pub fn rows(&self) -> usize {
        self.settings.len() + 2
    }

    /// The action the selected row is, if it is not a setting.
    pub fn action(&self) -> Option<Action> {
        match self.selected.checked_sub(self.settings.len()) {
            Some(0) => Some(Action::Restart),
            Some(_) => Some(Action::Quit),
            None => None,
        }
    }

    pub fn up(&mut self) {
        let n = self.rows();
        self.selected = (self.selected + n - 1) % n;
    }

    pub fn down(&mut self) {
        self.selected = (self.selected + 1) % self.rows();
    }

    /// The selected setting to its next (`step` 1) or previous (-1) value;
    /// "not set" sits before the first and after the last, except where the
    /// game was started with a value: the file can't unset what `run.conf`
    /// sets, so the menu doesn't offer it.
    pub fn change(&mut self, step: i32) {
        let row = self.selected;
        let Some(setting) = self.settings.get(row) else {
            // The action row takes no value.
            return;
        };
        let unset = usize::from(self.inherited[row].is_none());
        let at = match self.value(row) {
            None => 0,
            Some(v) => setting
                .choices
                .iter()
                .position(|c| c == v)
                .map_or(0, |i| i + unset),
        };
        let n = (setting.choices.len() + unset) as i32;
        let next = (at as i32 + step).rem_euclid(n) as usize;
        self.own[row] = Some(match next.checked_sub(unset) {
            Some(i) => Some(setting.choices[i].clone()),
            None => None,
        });
    }

    /// The selected setting back to what the game was started with: the
    /// file no longer holds it.
    pub fn reset(&mut self) {
        if let Some(v) = self.own.get_mut(self.selected) {
            *v = None;
        }
    }

    pub fn value(&self, row: usize) -> Option<&str> {
        match &self.own[row] {
            Some(own) => own.as_deref(),
            None => self.inherited[row].as_deref(),
        }
    }

    /// What applies for `row`: its value, else the default (`true`).
    pub fn effective(&self, row: usize) -> (&str, bool) {
        match self.value(row) {
            Some(v) => (v, false),
            None => (&self.settings[row].default, true),
        }
    }

    /// The file's text: a line for each setting the menu holds a value for
    /// (never one only inherited from `run.conf`).
    pub fn conf(&self) -> String {
        self.settings
            .iter()
            .zip(&self.own)
            .filter_map(|(s, v)| v.as_ref()?.as_ref().map(|v| format!("{}={v}\n", s.name)))
            .collect()
    }

    /// Written whole to a file beside it, then renamed over it: a run that
    /// reads it meanwhile, or a crash, never sees half a file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let part = path.with_extension("conf.part");
        std::fs::write(&part, self.conf())?;
        std::fs::rename(&part, path)
    }
}

/// `NAME=value` lines of the known settings (anything else is ignored, so a
/// hand-edited file can't make `run.sh` run what the menu doesn't list).
fn parse(settings: &[Setting], conf: &str) -> Vec<(String, String)> {
    conf.lines()
        .filter_map(|l| l.trim().split_once('='))
        .filter(|(n, v)| {
            settings.iter().any(|s| s.name == *n)
                && !v.is_empty()
                && v.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        })
        .map(|(n, v)| (n.to_owned(), v.to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFS: &str = "# header\n\n# Warm up.\n# More.\nVICTORY_WARM=\n\n# Size.\n# choices: a|b\nVICTORY_OUTPUT=a\nbad name=1\nMUTE=\n";

    fn none(_: &str) -> Option<String> {
        None
    }

    fn menu(conf: &str) -> Menu {
        Menu::new(parse_defs(DEFS), conf, none)
    }

    #[test]
    fn the_defaults_file_gives_names_help_choices_and_defaults() {
        let s = parse_defs(DEFS);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].name, "VICTORY_WARM");
        assert_eq!(s[0].help, "Warm up. More.");
        assert_eq!(s[0].choices, ["0", "1"]);
        assert_eq!(s[1].choices, ["a", "b"]);
        assert_eq!(s[1].default, "a");
        assert_eq!(s[2].help, "");
    }

    #[test]
    fn the_real_defaults_file_parses() {
        let text = include_str!("../../../run.conf.default");
        let s = parse_defs(text);
        assert!(s.len() >= 24);
        assert!(
            s.iter()
                .all(|s| !s.help.is_empty() && !s.choices.is_empty())
        );
        assert!(
            s.iter()
                .any(|s| s.name == "VICTORY_OUTPUT" && s.default == "2560x1440")
        );
    }

    #[test]
    fn cycles_through_unset_and_the_choices() {
        let mut m = menu("");
        assert_eq!(m.effective(0), ("", true));
        m.change(1);
        assert_eq!(m.value(0), Some("0"));
        m.change(1);
        assert_eq!(m.value(0), Some("1"));
        m.change(1);
        assert_eq!(m.value(0), None);
        m.change(-1);
        assert_eq!(m.value(0), Some("1"));
        m.reset();
        assert_eq!(m.effective(1), ("a", true));
    }

    #[test]
    fn the_file_round_trips_and_wins_over_the_environment() {
        let env = |n: &str| (n == "MUTE").then(|| "1".to_owned());
        let m = Menu::new(parse_defs(DEFS), "VICTORY_OUTPUT=b\nMUTE=0\n", env);
        assert_eq!(m.value(1), Some("b"));
        assert_eq!(m.value(2), Some("0"));
        assert_eq!(m.conf(), "VICTORY_OUTPUT=b\nMUTE=0\n");
        let m = Menu::new(parse_defs(DEFS), "", env);
        assert_eq!(m.value(2), Some("1"));
    }

    /// What `run.conf` sets is shown, but the file keeps only what the menu
    /// set: editing one setting must not freeze the others into the file.
    #[test]
    fn values_from_run_conf_are_shown_but_never_saved() {
        let env = |n: &str| (n == "MUTE").then(|| "1".to_owned());
        let mut m = Menu::new(parse_defs(DEFS), "", env);
        assert_eq!(m.value(2), Some("1"));
        assert_eq!(m.conf(), "");
        m.selected = 1;
        m.change(1);
        assert_eq!(m.conf(), "VICTORY_OUTPUT=a\n");
        // A setting run.conf sets cycles through its choices, never "not set".
        m.selected = 2;
        m.change(1);
        assert_eq!(m.value(2), Some("0"));
        m.change(1);
        assert_eq!(m.value(2), Some("1"));
        assert_eq!(m.conf(), "VICTORY_OUTPUT=a\nMUTE=1\n");
        // Cleared: back to what run.conf says, and out of the file.
        m.reset();
        assert_eq!(m.value(2), Some("1"));
        assert_eq!(m.conf(), "VICTORY_OUTPUT=a\n");
    }

    #[test]
    fn unknown_names_and_odd_values_are_dropped() {
        let m = menu("EVIL=1\nMUTE=$(rm -rf ~)\nVICTORY_WARM=0\n");
        assert_eq!(m.conf(), "VICTORY_WARM=0\n");
    }

    #[test]
    fn rows_the_game_turned_off_are_marked() {
        let dir = std::env::temp_dir().join(format!("victory-menu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("menu.conf");
        std::fs::write(attention_file(&file), "MUTE=needs a sound card\nOTHER=x\n").unwrap();
        let defs = dir.join("defs");
        std::fs::write(&defs, DEFS).unwrap();
        let m = Menu::load(&defs, &file);
        assert_eq!(m.attention_for(2), Some("needs a sound card"));
        assert_eq!(m.attention_for(0), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn selection_wraps() {
        let mut m = menu("");
        m.up();
        assert_eq!(m.action(), Some(Action::Quit));
        m.up();
        assert_eq!(m.action(), Some(Action::Restart));
        m.change(1);
        m.reset();
        assert_eq!(m.conf(), "");
        m.up();
        assert_eq!(m.selected, 2);
        m.down();
        m.down();
        m.down();
        assert_eq!(m.selected, 0);
        assert_eq!(m.action(), None);
        assert_eq!(
            restart_flag(Path::new("local/menu.conf")),
            Path::new("local/restart")
        );
    }
}
