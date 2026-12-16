//! Instant commands: common requests answered locally in about a millisecond,
//! with no AI call (docs/SPEED_ARCHITECTURE.md §3.2).
//!
//! The grammar is deliberately strict: the whole utterance must be one of the
//! forms below (polite words aside). Anything else goes to the planner, so
//! ordinary dictation such as "copy that, see you soon" is never mistaken for
//! a shortcut.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InstantCommand {
    /// Open a web address in the default browser.
    OpenUrl(String),
    /// Open a well-known user folder (downloads, documents, ...).
    OpenFolder(String),
    /// Scroll the target window. Positive `dy` scrolls down, positive `dx` right.
    Scroll { dx: i32, dy: i32 },
    /// Repeat the previous scroll or shortcut ("again", "more").
    Repeat,
    /// Press a key chord.
    Keys {
        keys: Vec<String>,
        label: String,
        /// Only meaningful in a web browser (tabs, back, reload).
        browser_only: bool,
    },
    /// Type exact text into the focused field.
    Type(String),
    /// Bring another window to the front.
    SwitchTo(String),
    /// minimize, maximize or restore the target window.
    Window(String),
}

impl InstantCommand {
    /// Short description for the overlay.
    pub fn label(&self) -> String {
        match self {
            Self::OpenUrl(url) => format!("Opening {url}"),
            Self::OpenFolder(folder) => format!("Opening {folder}"),
            Self::Scroll { dx, dy } => match (dx.signum(), dy.signum()) {
                (_, 1) => "Scrolling down".into(),
                (_, -1) => "Scrolling up".into(),
                (1, _) => "Scrolling right".into(),
                _ => "Scrolling left".into(),
            },
            Self::Repeat => "Repeating".into(),
            Self::Keys { label, .. } => label.clone(),
            Self::Type(_) => "Typing".into(),
            Self::SwitchTo(name) => format!("Switching to {name}"),
            Self::Window(command) => {
                let mut c = command.chars();
                match c.next() {
                    Some(f) => format!("{}{} window", f.to_uppercase(), c.as_str()),
                    None => "Window".into(),
                }
            }
        }
    }
    /// Commands that can be repeated with "again".
    pub fn repeatable(&self) -> bool {
        matches!(self, Self::Scroll { .. } | Self::Keys { .. })
    }
}

/// Well-known folders the router opens directly.
pub const KNOWN_FOLDERS: [&str; 7] = [
    "downloads",
    "documents",
    "desktop",
    "pictures",
    "music",
    "videos",
    "home",
];

/// Parses `command` (lowercase, polite prefix removed, see `intent`) into an
/// instant command. `original` is the raw transcript, used to keep the exact
/// casing and punctuation of text to type.
pub fn parse(command: &str, original: &str) -> Option<InstantCommand> {
    let command = trim_politeness(command);
    let c = command.as_str();
    if c.is_empty() {
        return None;
    }
    if let Some(url) = url_command(c) {
        return Some(InstantCommand::OpenUrl(url));
    }
    if let Some(folder) = folder_command(c) {
        return Some(InstantCommand::OpenFolder(folder));
    }
    if let Some(scroll) = scroll_command(c) {
        return Some(scroll);
    }
    if [
        "again",
        "do it again",
        "do that again",
        "one more time",
        "more",
        "a little more",
        "a bit more",
        "little more",
        "some more",
        "keep going",
        "keep scrolling",
        "scroll more",
        "scroll again",
    ]
    .contains(&c)
    {
        return Some(InstantCommand::Repeat);
    }
    if let Some(keys) = shortcut_command(c) {
        return Some(keys);
    }
    if let Some(rest) = c.strip_prefix("press ") {
        let keys = parse_keys(rest)?;
        let label = format!("Pressing {}", keys.join("+"));
        return Some(InstantCommand::Keys {
            keys,
            label,
            browser_only: false,
        });
    }
    if let Some(text) = type_command(c, original) {
        return Some(InstantCommand::Type(text));
    }
    if let Some(name) = c.strip_prefix("switch to ") {
        let name = name
            .trim_start_matches("the ")
            .trim_end_matches(" window")
            .trim_end_matches(" app")
            .trim();
        if !name.is_empty() && name.split_whitespace().count() <= 4 {
            return Some(InstantCommand::SwitchTo(name.to_string()));
        }
    }
    for command in ["minimize", "maximize", "restore"] {
        if window_command(c, command) {
            return Some(InstantCommand::Window(command.into()));
        }
    }
    None
}

fn trim_politeness(command: &str) -> String {
    let mut c = command.trim().trim_end_matches(['.', '?', '!']).trim().to_string();
    for suffix in [" please", " now", " for me", " thanks", " thank you"] {
        while let Some(rest) = c.strip_suffix(suffix) {
            c = rest.trim().to_string();
        }
    }
    c
}

/// File extensions that look like domains but are files or programs.
const FILE_EXTENSIONS: [&str; 16] = [
    "exe", "msc", "lnk", "bat", "cmd", "txt", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "pdf",
    "png", "jpg", "zip",
];

fn url_command(c: &str) -> Option<String> {
    let rest = [
        "open ",
        "go to ",
        "navigate to ",
        "visit ",
        "browse to ",
        "open up ",
        "take me to ",
    ]
    .iter()
    .find_map(|verb| c.strip_prefix(verb))?;
    let rest = rest
        .trim_start_matches("the website ")
        .trim_start_matches("website ")
        .trim_start_matches("the site ")
        .trim_end_matches(" website")
        .trim_end_matches(" in the browser")
        .trim_end_matches(" in browser")
        .trim();
    let candidate = rest.replace(" dot ", ".").replace(" slash ", "/");
    if candidate.contains(' ') {
        return None;
    }
    looks_like_url(&candidate)
}

/// Accepts `example.com`, `www.example.co.uk/path`, `https://x.org`, and returns
/// a full https URL; rejects file names and anything with odd characters.
pub fn looks_like_url(candidate: &str) -> Option<String> {
    let candidate = candidate.trim().trim_end_matches(['.', ',', '!']);
    let (scheme, rest) = if let Some(rest) = candidate.strip_prefix("https://") {
        ("https://", rest)
    } else if let Some(rest) = candidate.strip_prefix("http://") {
        ("http://", rest)
    } else {
        ("https://", candidate)
    };
    let host = rest.split(['/', '?', '#']).next()?;
    let path = &rest[host.len()..];
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|l| l.is_empty() || l.len() > 63) {
        return None;
    }
    if !host
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '.')
    {
        return None;
    }
    let tld = labels.last()?;
    if tld.len() < 2 || !tld.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return None;
    }
    if FILE_EXTENSIONS.contains(&tld.to_ascii_lowercase().as_str()) {
        return None;
    }
    if !path.chars().all(|ch| {
        ch.is_ascii_alphanumeric() || "/-._~?#=&%+:@".contains(ch)
    }) {
        return None;
    }
    Some(format!("{scheme}{}{path}", host.to_ascii_lowercase()))
}

fn folder_command(c: &str) -> Option<String> {
    let rest = c.strip_prefix("open ").or_else(|| c.strip_prefix("show "))?;
    let words: Vec<&str> = rest.split_whitespace().collect();
    let (has_my, words) = match words.first() {
        Some(&"my") => (true, &words[1..]),
        Some(&"the") => (false, &words[1..]),
        _ => (false, &words[..]),
    };
    let (has_folder, words) = match words.last() {
        Some(&"folder") => (true, &words[..words.len() - 1]),
        _ => (false, words),
    };
    if words.len() != 1 {
        return None;
    }
    let name = match words[0] {
        "download" | "downloads" => "downloads",
        "document" | "documents" => "documents",
        "desktop" => "desktop",
        "pictures" | "picture" | "photos" => "pictures",
        "music" => "music",
        "videos" | "video" => "videos",
        "home" | "user" => "home",
        _ => return None,
    };
    // "open music" or "open photos" may mean an app of that name; only the
    // unambiguous folders open without the word "folder" or "my".
    let bare_ok = ["downloads", "documents"].contains(&name);
    (bare_ok || has_my || has_folder).then(|| name.to_string())
}

fn scroll_command(c: &str) -> Option<InstantCommand> {
    match c {
        "page down" => return keys(&["pagedown"], "Page down", false),
        "page up" => return keys(&["pageup"], "Page up", false),
        "scroll to the top" | "scroll to top" | "go to the top" | "go to top" => {
            return keys(&["ctrl", "home"], "Scrolling to the top", false)
        }
        "scroll to the bottom" | "scroll to bottom" | "go to the bottom" | "go to bottom" => {
            return keys(&["ctrl", "end"], "Scrolling to the bottom", false)
        }
        _ => {}
    }
    let rest = c.strip_prefix("scroll ")?;
    let mut words = rest.split_whitespace();
    let direction = words.next()?;
    let amount_words = words.collect::<Vec<_>>().join(" ");
    let amount = match amount_words.as_str() {
        "" => 5,
        "a bit" | "a little" | "a little bit" | "slightly" | "little" => 2,
        "more" | "a bit more" | "some more" => 5,
        "a lot" | "way" | "a lot more" | "much more" => 15,
        _ => return None,
    };
    Some(match direction {
        "down" => InstantCommand::Scroll { dx: 0, dy: amount },
        "up" => InstantCommand::Scroll { dx: 0, dy: -amount },
        "right" => InstantCommand::Scroll { dx: amount, dy: 0 },
        "left" => InstantCommand::Scroll { dx: -amount, dy: 0 },
        _ => return None,
    })
}

fn keys(keys: &[&str], label: &str, browser_only: bool) -> Option<InstantCommand> {
    Some(InstantCommand::Keys {
        keys: keys.iter().map(|k| k.to_string()).collect(),
        label: label.into(),
        browser_only,
    })
}

fn shortcut_command(c: &str) -> Option<InstantCommand> {
    let browser: &[(&[&str], &[&str], &str)] = &[
        (
            &["new tab", "open a new tab", "open new tab", "open a tab"],
            &["ctrl", "t"],
            "Opening a new tab",
        ),
        (
            &["close tab", "close this tab", "close the tab", "close the current tab"],
            &["ctrl", "w"],
            "Closing the tab",
        ),
        (
            &["next tab", "go to the next tab", "switch to the next tab"],
            &["ctrl", "tab"],
            "Next tab",
        ),
        (
            &["previous tab", "go to the previous tab", "last tab", "switch to the previous tab"],
            &["ctrl", "shift", "tab"],
            "Previous tab",
        ),
        (
            &["reopen tab", "reopen the tab", "reopen closed tab", "reopen the closed tab", "reopen the last tab"],
            &["ctrl", "shift", "t"],
            "Reopening the closed tab",
        ),
        (
            &["reload", "refresh", "reload the page", "refresh the page", "reload this page", "refresh this page", "reload page", "refresh page"],
            &["f5"],
            "Reloading",
        ),
        (&["go back", "back", "go back a page"], &["alt", "left"], "Going back"),
        (&["go forward", "forward", "go forward a page"], &["alt", "right"], "Going forward"),
        (
            &["find on page", "find in page", "find on this page", "search this page", "search on page"],
            &["ctrl", "f"],
            "Find on page",
        ),
    ];
    for (phrases, chord, label) in browser {
        if phrases.contains(&c) {
            return keys(chord, label, true);
        }
    }
    let general: &[(&[&str], &[&str], &str)] = &[
        (&["zoom in"], &["ctrl", "="], "Zooming in"),
        (&["zoom out"], &["ctrl", "-"], "Zooming out"),
        (&["reset zoom", "reset the zoom", "actual size"], &["ctrl", "0"], "Resetting zoom"),
        (&["undo", "undo that", "undo it", "undo the last change"], &["ctrl", "z"], "Undo"),
        (&["redo", "redo that", "redo it"], &["ctrl", "y"], "Redo"),
        (&["copy", "copy this", "copy it", "copy the selection", "copy selection"], &["ctrl", "c"], "Copying"),
        (&["cut", "cut this", "cut it", "cut the selection"], &["ctrl", "x"], "Cutting"),
        (&["paste", "paste it", "paste here", "paste this"], &["ctrl", "v"], "Pasting"),
        (&["select all", "select everything"], &["ctrl", "a"], "Selecting all"),
        (&["save", "save it", "save this", "save the file", "save file", "save the document"], &["ctrl", "s"], "Saving"),
    ];
    for (phrases, chord, label) in general {
        if phrases.contains(&c) {
            return keys(chord, label, false);
        }
    }
    None
}

/// Key names the executor understands (lowercase).
pub const KEY_NAMES: [&str; 37] = [
    "enter", "tab", "escape", "backspace", "delete", "ctrl", "alt", "shift", "meta", "space",
    "up", "down", "left", "right", "home", "end", "pageup", "pagedown", "insert", "f1", "f2",
    "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12", "printscreen", "capslock",
    "menu", "plus", "minus", "comma",
];

/// Maps a spoken key name to the executor's name; single characters pass.
pub fn key_name(word: &str) -> Option<String> {
    let w = word.trim().to_lowercase();
    let mapped = match w.as_str() {
        "control" | "ctl" | "ctrl" => "ctrl",
        "esc" | "escape" => "escape",
        "return" | "enter" => "enter",
        "spacebar" | "space" => "space",
        "del" | "delete" => "delete",
        "windows" | "win" | "meta" | "super" | "start" => "meta",
        "option" | "alt" => "alt",
        "pgdn" => "pagedown",
        "pgup" => "pageup",
        other => other,
    };
    if KEY_NAMES.contains(&mapped) {
        return Some(mapped.to_string());
    }
    let mut chars = mapped.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if ch.is_ascii_graphic() => Some(ch.to_string()),
        _ => None,
    }
}

/// "ctrl+shift+t", "control shift t", "page down", "enter".
pub fn parse_keys(text: &str) -> Option<Vec<String>> {
    let text = text
        .trim()
        .trim_end_matches(['.', '!'])
        .replace("page down", "pagedown")
        .replace("page up", "pageup")
        .replace("up arrow", "up")
        .replace("down arrow", "down")
        .replace("left arrow", "left")
        .replace("right arrow", "right")
        .replace("arrow up", "up")
        .replace("arrow down", "down")
        .replace("arrow left", "left")
        .replace("arrow right", "right")
        .replace("the ", "")
        .replace(" key", "")
        .replace(" and ", " ")
        .replace(" plus ", "+");
    let tokens: Vec<&str> = text
        .split(|ch: char| ch == '+' || ch.is_whitespace())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() || tokens.len() > 5 {
        return None;
    }
    let keys: Option<Vec<String>> = tokens.iter().map(|t| key_name(t)).collect();
    let keys = keys?;
    let mut unique = keys.clone();
    unique.sort();
    unique.dedup();
    (unique.len() == keys.len()).then_some(keys)
}

fn type_command(c: &str, original: &str) -> Option<String> {
    let rest = c
        .strip_prefix("type ")
        .or_else(|| c.strip_prefix("type: "))
        .or_else(|| c.strip_prefix("type:"))?;
    // "type hello in notepad" or "type x and press enter" are multi-step tasks.
    for joiner in [" in ", " into ", " and ", " then ", " on "] {
        if rest.contains(joiner) {
            return None;
        }
    }
    // Keep the speaker's casing and punctuation: take the original text after
    // the word "type".
    let lower = original.to_lowercase();
    let at = find_word(&lower, "type")?;
    let text = original[at + 4..]
        .trim()
        .trim_start_matches([':', ','])
        .trim();
    let text = text
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .or_else(|| text.strip_prefix('“').and_then(|t| t.strip_suffix('”')))
        .unwrap_or(text);
    let text = text.strip_suffix('.').unwrap_or(text).trim();
    (!text.is_empty() && text.chars().count() <= 2000).then(|| text.to_string())
}

fn find_word(haystack: &str, word: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = haystack[from..].find(word) {
        let at = from + i;
        let before = haystack[..at].chars().next_back();
        let after = haystack[at + word.len()..].chars().next();
        if !before.is_some_and(|ch| ch.is_alphanumeric())
            && !after.is_some_and(|ch| ch.is_alphanumeric())
        {
            return Some(at);
        }
        from = at + word.len();
    }
    None
}

fn window_command(c: &str, command: &str) -> bool {
    let Some(rest) = c.strip_prefix(command) else {
        return false;
    };
    [
        "",
        " this",
        " it",
        " the window",
        " this window",
        " window",
        " the app",
        " this app",
        " the current window",
    ]
    .contains(&rest)
}

/// Windows process names for spoken application names in "switch to X".
pub fn process_aliases(name: &str) -> Vec<String> {
    let n = name.to_lowercase();
    let mut aliases = vec![n.replace(' ', "")];
    let extra: &[&str] = match n.as_str() {
        "edge" | "microsoft edge" => &["msedge"],
        "word" | "microsoft word" => &["winword"],
        "powerpoint" => &["powerpnt"],
        "file explorer" | "explorer" | "files" => &["explorer"],
        "vs code" | "visual studio code" | "code" | "vscode" => &["code"],
        "terminal" | "windows terminal" => &["windowsterminal"],
        "chrome" | "google chrome" => &["chrome"],
        "firefox" => &["firefox"],
        "outlook" => &["outlook", "olk"],
        "teams" | "microsoft teams" => &["ms-teams", "teams"],
        "notepad" => &["notepad"],
        "calculator" => &["calculatorapp", "calc"],
        _ => &[],
    };
    aliases.extend(extra.iter().map(|s| s.to_string()));
    aliases
}

/// Executable stems of known web browsers.
pub const BROWSERS: [&str; 8] = [
    "chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "arc", "librewolf",
];

pub fn is_browser(process_path: &str) -> bool {
    let stem = std::path::Path::new(&process_path.replace('\\', "/"))
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_lowercase();
    BROWSERS.contains(&stem.as_str())
}

/// Picks the window for "switch to X": a window whose process name matches
/// the spoken name (most recent first), else a unique title match.
pub fn pick_window<'a>(
    name: &str,
    windows: &'a [(super::types::WindowTarget, String)],
) -> Option<&'a super::types::WindowTarget> {
    let aliases = process_aliases(name);
    let by_process = windows.iter().find(|(_, process)| {
        let stem = std::path::Path::new(&process.replace('\\', "/"))
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_lowercase();
        !stem.is_empty() && aliases.contains(&stem)
    });
    if let Some((w, _)) = by_process {
        return Some(w);
    }
    let needle = name.to_lowercase();
    let titled: Vec<_> = windows
        .iter()
        .filter(|(w, _)| w.title.to_lowercase().contains(&needle))
        .collect();
    (titled.len() == 1).then(|| &titled[0].0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::types::WindowTarget;

    fn p(text: &str) -> Option<InstantCommand> {
        let lower = text.to_lowercase();
        parse(lower.trim_end_matches('.'), text)
    }

    #[test]
    fn urls_open_directly() {
        assert_eq!(p("open youtube.com"), Some(InstantCommand::OpenUrl("https://youtube.com".into())));
        assert_eq!(
            p("go to github.com/trending"),
            Some(InstantCommand::OpenUrl("https://github.com/trending".into()))
        );
        assert_eq!(p("open youtube dot com"), Some(InstantCommand::OpenUrl("https://youtube.com".into())));
        assert_eq!(p("visit https://example.org/a?b=1"), Some(InstantCommand::OpenUrl("https://example.org/a?b=1".into())));
        assert_eq!(p("open notepad.exe"), None);
        assert_eq!(p("open report.pdf"), None);
        assert_eq!(p("open youtube and play music"), None);
        assert_eq!(looks_like_url("bad_host.com"), None);
        assert_eq!(looks_like_url("example.c0m"), None);
        assert_eq!(looks_like_url("localhost"), None);
    }

    #[test]
    fn folders_need_unambiguous_wording() {
        assert_eq!(p("open downloads"), Some(InstantCommand::OpenFolder("downloads".into())));
        assert_eq!(p("open my documents"), Some(InstantCommand::OpenFolder("documents".into())));
        assert_eq!(p("open the desktop folder"), Some(InstantCommand::OpenFolder("desktop".into())));
        assert_eq!(p("open music"), None, "may be an app called Music");
        assert_eq!(p("open my music"), Some(InstantCommand::OpenFolder("music".into())));
        assert_eq!(p("open the downloads folder please"), Some(InstantCommand::OpenFolder("downloads".into())));
    }

    #[test]
    fn scrolling_and_repeat() {
        assert_eq!(p("scroll down"), Some(InstantCommand::Scroll { dx: 0, dy: 5 }));
        assert_eq!(p("Scroll up a bit."), Some(InstantCommand::Scroll { dx: 0, dy: -2 }));
        assert_eq!(p("scroll down a lot"), Some(InstantCommand::Scroll { dx: 0, dy: 15 }));
        assert_eq!(p("scroll right"), Some(InstantCommand::Scroll { dx: 5, dy: 0 }));
        assert_eq!(p("scroll down to the comments"), None);
        assert_eq!(p("again"), Some(InstantCommand::Repeat));
        assert_eq!(p("a little more"), Some(InstantCommand::Repeat));
        assert!(matches!(p("page down"), Some(InstantCommand::Keys { keys, .. }) if keys == ["pagedown"]));
        assert!(matches!(p("scroll to the top"), Some(InstantCommand::Keys { keys, .. }) if keys == ["ctrl", "home"]));
    }

    #[test]
    fn shortcuts_match_whole_utterances_only() {
        assert!(matches!(p("new tab"), Some(InstantCommand::Keys { keys, browser_only: true, .. }) if keys == ["ctrl", "t"]));
        assert!(matches!(p("Refresh the page."), Some(InstantCommand::Keys { keys, browser_only: true, .. }) if keys == ["f5"]));
        assert!(matches!(p("go back"), Some(InstantCommand::Keys { keys, .. }) if keys == ["alt", "left"]));
        assert!(matches!(p("undo"), Some(InstantCommand::Keys { keys, browser_only: false, .. }) if keys == ["ctrl", "z"]));
        assert!(matches!(p("save the file please"), Some(InstantCommand::Keys { keys, .. }) if keys == ["ctrl", "s"]));
        assert!(matches!(p("zoom in"), Some(InstantCommand::Keys { keys, .. }) if keys == ["ctrl", "="]));
        // Dictation that merely starts with a shortcut word stays dictation.
        assert_eq!(p("copy that"), None);
        assert_eq!(p("save the document as report"), None);
        assert_eq!(p("back to the drawing board"), None);
        assert_eq!(p("new tab with my email"), None);
    }

    #[test]
    fn press_parses_key_chords() {
        let keys = |t: &str| match p(t) {
            Some(InstantCommand::Keys { keys, .. }) => Some(keys),
            _ => None,
        };
        assert_eq!(keys("press ctrl+shift+t"), Some(vec!["ctrl".into(), "shift".into(), "t".into()]));
        assert_eq!(keys("Press Control Shift T."), Some(vec!["ctrl".into(), "shift".into(), "t".into()]));
        assert_eq!(keys("press enter"), Some(vec!["enter".into()]));
        assert_eq!(keys("press the escape key"), Some(vec!["escape".into()]));
        assert_eq!(keys("press page down"), Some(vec!["pagedown".into()]));
        assert_eq!(keys("press alt f4"), Some(vec!["alt".into(), "f4".into()]));
        assert_eq!(keys("press the big red button"), None);
        assert_eq!(keys("press ctrl ctrl"), None);
    }

    #[test]
    fn type_keeps_original_text() {
        assert_eq!(p("Type hello there."), Some(InstantCommand::Type("hello there".into())));
        assert_eq!(
            p("Type: \"Meeting at 5, OK?\""),
            Some(InstantCommand::Type("Meeting at 5, OK?".into()))
        );
        assert_eq!(p("type hello in notepad"), None);
        assert_eq!(p("type my name and press enter"), None);
        assert_eq!(find_word("typewriter type x", "type"), Some(11));
    }

    #[test]
    fn window_commands() {
        assert_eq!(p("switch to Chrome"), Some(InstantCommand::SwitchTo("chrome".into())));
        assert_eq!(p("switch to the notepad window"), Some(InstantCommand::SwitchTo("notepad".into())));
        assert_eq!(p("minimize"), Some(InstantCommand::Window("minimize".into())));
        assert_eq!(p("maximize this window"), Some(InstantCommand::Window("maximize".into())));
        assert_eq!(p("minimize all my worries"), None);
        assert_eq!(InstantCommand::Window("maximize".into()).label(), "Maximize window");
    }

    #[test]
    fn switch_prefers_process_then_unique_title() {
        let w = |handle: i64, title: &str| WindowTarget { handle, pid: handle as u32, title: title.into() };
        let windows = vec![
            (w(1, "Inbox - Outlook"), r"C:\Program Files\Microsoft Office\OUTLOOK.EXE".to_string()),
            (w(2, "News - Microsoft\u{200b} Edge"), r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".to_string()),
            (w(3, "Report.docx - Word"), r"C:\Program Files\Microsoft Office\WINWORD.EXE".to_string()),
            (w(4, "Untitled - Notepad"), r"C:\Windows\notepad.exe".to_string()),
            (w(5, "notes.txt - Notepad"), r"C:\Windows\notepad.exe".to_string()),
        ];
        assert_eq!(pick_window("edge", &windows).map(|w| w.handle), Some(2));
        assert_eq!(pick_window("word", &windows).map(|w| w.handle), Some(3));
        assert_eq!(pick_window("notepad", &windows).map(|w| w.handle), Some(4), "most recent first");
        assert_eq!(pick_window("report", &windows).map(|w| w.handle), Some(3));
        assert_eq!(pick_window("spotify", &windows), None);
        assert!(is_browser(r"C:\Program Files\Google\Chrome\Application\chrome.exe"));
        assert!(!is_browser(r"C:\Windows\notepad.exe"));
    }
}
