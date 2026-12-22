//! Named colours of the interface, so the look can change in one place.

use crate::terminfo::Colors;
use crossterm::style::Color;
use serde_json::{Map, Value};

/// The theme used when none is chosen.
pub const DEFAULT_THEME: &str = "ansi";

/// The environment variable that selects a theme.
pub const THEME_ENV: &str = "BORRIL_THEME";

/// What a piece of text means, which the theme turns into a colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Hue {
    /// The terminal's own foreground.
    #[default]
    Default,
    /// Secondary text: status, hints, finished tool output.
    Muted,
    /// Highlights such as the prompt and headings.
    Accent,
    /// Failures.
    Error,
    /// Questions and warnings.
    Warn,
    /// Success marks.
    Success,
    /// Added lines of a diff.
    Added,
    /// Removed lines of a diff.
    Removed,
    /// Tool names.
    Tool,
    /// Inline code, unhighlighted or indented code blocks, and inline or display math.
    Code,
    /// Link text and URLs.
    Link,
    /// Keywords in code.
    Keyword,
    /// String literals in code.
    String,
    /// Comments in code.
    Comment,
    /// Numbers and constants in code.
    Number,
    /// Function names in code.
    Function,
    /// Type names in code.
    Type,
    /// The outline of the input box and other quiet chrome.
    Border,
}

/// A background that marks a whole row, such as an added or removed diff line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Back {
    /// The terminal's own background.
    #[default]
    None,
    /// An added line.
    Added,
    /// The number and sign of an added line.
    AddedGutter,
    /// A removed line.
    Removed,
    /// The number and sign of a removed line.
    RemovedGutter,
    /// A message the user sent.
    User,
}

/// Whether a theme's colours were chosen for a dark or a light background.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shade {
    /// The terminal's own palette, whose background is not known.
    Terminal,
    /// A dark background.
    Dark,
    /// A light background.
    Light,
    /// No colours at all.
    Mono,
}

/// How a piece of text is drawn, independent of the terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Style {
    /// Its colour.
    pub hue: Hue,
    /// Bold.
    pub bold: bool,
    /// Italic.
    pub italic: bool,
    /// Faint.
    pub dim: bool,
    /// Underlined.
    pub underline: bool,
    /// Struck through.
    pub strike: bool,
    /// The background behind the text.
    pub back: Back,
    /// Drawn with foreground and background swapped, as selected text is.
    pub inverse: bool,
}

impl Style {
    /// A style of one colour and no attributes.
    pub const fn hue(hue: Hue) -> Self {
        Self {
            hue,
            bold: false,
            italic: false,
            dim: false,
            underline: false,
            strike: false,
            back: Back::None,
            inverse: false,
        }
    }

    /// The same style, on the background `back`.
    pub const fn on(mut self, back: Back) -> Self {
        self.back = back;
        self
    }

    /// The same style, with foreground and background swapped.
    pub const fn inverse(mut self) -> Self {
        self.inverse = true;
        self
    }

    /// The same style, bold.
    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    /// The same style, faint.
    pub const fn dim(mut self) -> Self {
        self.dim = true;
        self
    }

    /// The same style, italic.
    pub const fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    /// The same style, underlined.
    pub const fn underline(mut self) -> Self {
        self.underline = true;
        self
    }
}

/// The colour of each [`Hue`]. `None` keeps the terminal's foreground.
///
/// The default uses the sixteen ANSI colours, which every terminal theme already adapts to
/// a dark or a light background, so text stays readable on both. The named themes use the
/// 256-colour palette and are chosen explicitly with `--theme`, `BORRIL_THEME`, `[ui] theme`
/// or `/theme`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theme {
    /// Name of the theme.
    pub name: &'static str,
    /// Secondary text.
    pub muted: Option<Color>,
    /// Highlights.
    pub accent: Option<Color>,
    /// Failures.
    pub error: Option<Color>,
    /// Questions and warnings.
    pub warn: Option<Color>,
    /// Success marks.
    pub success: Option<Color>,
    /// Added diff lines.
    pub added: Option<Color>,
    /// Removed diff lines.
    pub removed: Option<Color>,
    /// Tool names.
    pub tool: Option<Color>,
    /// Code.
    pub code: Option<Color>,
    /// Links.
    pub link: Option<Color>,
    /// Keywords.
    pub keyword: Option<Color>,
    /// Strings.
    pub string: Option<Color>,
    /// Comments.
    pub comment: Option<Color>,
    /// Numbers and constants.
    pub number: Option<Color>,
    /// Functions.
    pub function: Option<Color>,
    /// Types.
    pub r#type: Option<Color>,
    /// The input box outline. `None` draws it faint in the terminal's foreground.
    pub border: Option<Color>,
    /// The background the colours were chosen for, which decides the diff backgrounds.
    pub shade: Shade,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            name: DEFAULT_THEME,
            muted: None,
            accent: Some(Color::Cyan),
            error: Some(Color::Red),
            warn: Some(Color::Yellow),
            success: Some(Color::Green),
            added: Some(Color::Green),
            removed: Some(Color::Red),
            tool: Some(Color::Blue),
            code: Some(Color::Cyan),
            link: Some(Color::Blue),
            keyword: Some(Color::Magenta),
            string: Some(Color::Green),
            comment: None,
            number: Some(Color::Yellow),
            function: Some(Color::Blue),
            r#type: Some(Color::Cyan),
            border: Some(Color::DarkGrey),
            shade: Shade::Terminal,
        }
    }
}

fn palette(name: &'static str, shade: Shade, colors: [Option<u8>; 16]) -> Theme {
    let c = |n: Option<u8>| n.map(Color::AnsiValue);
    Theme {
        name,
        muted: c(colors[0]),
        accent: c(colors[1]),
        error: c(colors[2]),
        warn: c(colors[3]),
        success: c(colors[4]),
        added: c(colors[5]),
        removed: c(colors[6]),
        tool: c(colors[7]),
        code: c(colors[8]),
        link: c(colors[9]),
        keyword: c(colors[10]),
        string: c(colors[11]),
        comment: c(colors[12]),
        number: c(colors[13]),
        function: c(colors[14]),
        r#type: c(colors[15]),
        border: c(colors[0]),
        shade,
    }
}

fn borril() -> Theme {
    palette(
        "borril",
        Shade::Dark,
        [
            245, 39, 203, 221, 114, 114, 203, 75, 116, 75, 177, 114, 242, 221, 75, 80,
        ]
        .map(Some),
    )
}

fn daylight() -> Theme {
    palette(
        "daylight",
        Shade::Light,
        [
            59, 25, 124, 94, 29, 29, 124, 61, 25, 25, 127, 29, 243, 130, 61, 30,
        ]
        .map(Some),
    )
}

impl Theme {
    /// The names of the built-in themes, the default first.
    pub const fn names() -> &'static [&'static str] {
        &[
            "ansi",
            "borril",
            "daylight",
            "nord",
            "dracula",
            "gruvbox",
            "solarized-dark",
            "solarized-light",
            "mono",
        ]
    }

    /// The theme with the given name, or `None` when no built-in has that name.
    pub fn named(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "ansi" | "default" | "system" => Some(Self::default()),
            "borril" => Some(borril()),
            "daylight" => Some(daylight()),
            "nord" => Some(palette(
                "nord",
                Shade::Dark,
                [
                    Some(245),
                    Some(110),
                    Some(167),
                    Some(221),
                    Some(150),
                    Some(150),
                    Some(167),
                    Some(109),
                    Some(116),
                    Some(109),
                    Some(176),
                    Some(150),
                    Some(243),
                    Some(179),
                    Some(110),
                    Some(116),
                ],
            )),
            "dracula" => Some(palette(
                "dracula",
                Shade::Dark,
                [
                    Some(245),
                    Some(141),
                    Some(203),
                    Some(228),
                    Some(120),
                    Some(120),
                    Some(203),
                    Some(117),
                    Some(117),
                    Some(141),
                    Some(212),
                    Some(228),
                    Some(243),
                    Some(141),
                    Some(120),
                    Some(117),
                ],
            )),
            "gruvbox" => Some(palette(
                "gruvbox",
                Shade::Dark,
                [
                    Some(245),
                    Some(214),
                    Some(167),
                    Some(214),
                    Some(142),
                    Some(142),
                    Some(167),
                    Some(109),
                    Some(109),
                    Some(109),
                    Some(168),
                    Some(142),
                    Some(245),
                    Some(208),
                    Some(142),
                    Some(109),
                ],
            )),
            "solarized-dark" => Some(palette(
                "solarized-dark",
                Shade::Dark,
                [
                    Some(241),
                    Some(37),
                    Some(160),
                    Some(136),
                    Some(64),
                    Some(64),
                    Some(160),
                    Some(33),
                    Some(37),
                    Some(33),
                    Some(125),
                    Some(64),
                    Some(241),
                    Some(166),
                    Some(33),
                    Some(37),
                ],
            )),
            "solarized-light" => Some(palette(
                "solarized-light",
                Shade::Light,
                [
                    Some(240),
                    Some(30),
                    Some(160),
                    Some(136),
                    Some(64),
                    Some(64),
                    Some(160),
                    Some(25),
                    Some(30),
                    Some(25),
                    Some(125),
                    Some(64),
                    Some(244),
                    Some(166),
                    Some(25),
                    Some(30),
                ],
            )),
            "mono" | "plain" => Some(palette("mono", Shade::Mono, [None; 16])),
            _ => None,
        }
    }

    /// The colour of `hue`.
    pub fn color(&self, hue: Hue) -> Option<Color> {
        match hue {
            Hue::Default => None,
            Hue::Muted => self.muted,
            Hue::Accent => self.accent,
            Hue::Error => self.error,
            Hue::Warn => self.warn,
            Hue::Success => self.success,
            Hue::Added => self.added,
            Hue::Removed => self.removed,
            Hue::Tool => self.tool,
            Hue::Code => self.code,
            Hue::Link => self.link,
            Hue::Keyword => self.keyword,
            Hue::String => self.string,
            Hue::Comment => self.comment,
            Hue::Number => self.number,
            Hue::Function => self.function,
            Hue::Type => self.r#type,
            Hue::Border => self.border,
        }
    }

    /// The colour of `hue` on the terminal's own background, which is `light` when known.
    ///
    /// The default theme draws code in a violet of its own where the terminal has more than
    /// sixteen colours, since many palettes make cyan hard to tell from plain text.
    pub fn ink(&self, hue: Hue, colors: Colors, light: Option<bool>) -> Option<Color> {
        if self.shade == Shade::Terminal && hue == Hue::Code && colors != Colors::Basic {
            return Some(Color::AnsiValue(match light {
                Some(true) => 61,
                Some(false) => 147,
                None => 105,
            }));
        }
        self.color(hue)
    }

    /// Whether `hue` is drawn faint, as muted text and comments are.
    pub fn faint(&self, hue: Hue) -> bool {
        matches!(hue, Hue::Muted | Hue::Comment) || (hue == Hue::Border && self.border.is_none())
    }

    /// The colour of the background `back` on a terminal with that many `colors`, whose own
    /// background is `light` when known.
    ///
    /// Sixteen-colour terminals get the basic green and red. Others get deep tones with a dark
    /// theme and pale ones with a light theme; the default theme takes the deep ones unless the
    /// terminal is known to be light. The mono theme has none, so its rows rely on the `+`, `-`
    /// and `›` markers.
    pub fn background(&self, back: Back, colors: Colors, light: Option<bool>) -> Option<Color> {
        if self.shade == Shade::Mono {
            return None;
        }
        let pale = self.pale(light);
        let (basic, rgb, indexed) = match (back, pale) {
            (Back::None, _) => return None,
            (Back::Added, false) => (Color::DarkGreen, (6, 58, 18), 22),
            (Back::Added, true) => (Color::DarkGreen, (200, 247, 210), 194),
            (Back::AddedGutter, false) => (Color::DarkGreen, (18, 98, 38), 28),
            (Back::AddedGutter, true) => (Color::DarkGreen, (145, 226, 165), 157),
            (Back::Removed, false) => (Color::DarkRed, (88, 14, 14), 52),
            (Back::Removed, true) => (Color::DarkRed, (255, 220, 216), 224),
            (Back::RemovedGutter, false) => (Color::DarkRed, (140, 28, 28), 88),
            (Back::RemovedGutter, true) => (Color::DarkRed, (255, 176, 170), 217),
            (Back::User, false) => (Color::DarkGrey, (50, 50, 50), 236),
            (Back::User, true) => (Color::Grey, (232, 232, 232), 254),
        };
        Some(match colors {
            Colors::Basic => basic,
            Colors::Indexed => Color::AnsiValue(indexed),
            Colors::Rgb => Color::from(rgb),
        })
    }

    /// The colour of `hue` on a [`background`](Self::background).
    ///
    /// The terminal's own colours were not chosen for that background, so the default theme
    /// borrows those of a named one, and plain text gets a colour of its own unless the
    /// terminal's background is known to be alike.
    pub fn color_on_background(&self, hue: Hue, light: Option<bool>) -> Option<Color> {
        let pale = self.pale(light);
        let hue = if hue == Hue::Comment { Hue::Muted } else { hue };
        let color = match (self.shade, pale) {
            (Shade::Terminal, false) => borril().color(hue),
            (Shade::Terminal, true) => daylight().color(hue),
            _ => self.color(hue),
        };
        let plain = Color::AnsiValue(if pale { 235 } else { 253 });
        color.or((light != Some(pale)).then_some(plain))
    }

    fn pale(&self, light: Option<bool>) -> bool {
        match self.shade {
            Shade::Dark => false,
            Shade::Light => true,
            Shade::Terminal | Shade::Mono => light == Some(true),
        }
    }
}

/// The `[ui]` settings the terminal interface reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiConfig {
    /// The preset named by `[ui] theme`, already validated.
    pub theme: Option<String>,
}

impl UiConfig {
    /// Reads and validates the `[ui]` table.
    ///
    /// # Errors
    ///
    /// Returns a message naming `ui.<key>` for an unknown key, a wrong type or an unknown theme.
    pub fn from_table(table: &Map<String, Value>) -> Result<Self, String> {
        for key in table.keys() {
            if key != "theme" {
                return Err(format!("unknown key 'ui.{key}'; expected ui.theme"));
            }
        }
        let theme = match table.get("theme") {
            None => None,
            Some(Value::String(name)) if name.trim().is_empty() => None,
            Some(Value::String(name)) => Some(
                Theme::named(name)
                    .ok_or_else(|| {
                        format!(
                            "ui.theme: unknown theme {name:?}; choose one of {}",
                            Theme::names().join(", ")
                        )
                    })?
                    .name
                    .to_string(),
            ),
            Some(_) => return Err("ui.theme must be a string naming a theme".into()),
        };
        Ok(Self { theme })
    }
}

/// Validates the `[ui]` table of a loaded config file, naming the file on error.
///
/// # Errors
///
/// Returns a message naming `ui.<key>` for an unknown key, a wrong type or an unknown theme.
pub fn config_ui(file: &borril_runtime::ConfigFile) -> Result<UiConfig, String> {
    UiConfig::from_table(&file.ui).map_err(|e| format!("{}: {e}", file.path.display()))
}

/// What `/theme [NAME]` asks the interface to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThemeCommand {
    /// Show the preset list.
    List,
    /// Select a preset.
    Select(Theme),
}

/// Parses the argument of `/theme`.
///
/// # Errors
///
/// Returns a message listing the valid themes when the name is unknown.
pub fn parse_theme_command(arg: &str) -> Result<ThemeCommand, String> {
    let arg = arg.trim();
    if arg.is_empty() || arg.eq_ignore_ascii_case("list") {
        return Ok(ThemeCommand::List);
    }
    Theme::named(arg).map(ThemeCommand::Select).ok_or_else(|| {
        format!(
            "unknown theme {arg:?}; choose one of {}",
            Theme::names().join(", ")
        )
    })
}

/// Resolves the theme from the flag, `BORRIL_THEME`, `[ui] theme` and the default.
///
/// # Errors
///
/// Returns a message naming the source when `--theme` is given but is empty or not a known
/// theme, or when a non-empty `BORRIL_THEME` or `ui.theme` value is not a known theme.
/// Blank environment and config values are ignored.
pub fn resolve_theme(
    flag: Option<&str>,
    env: Option<&str>,
    config: Option<&str>,
) -> Result<Theme, String> {
    let picked = flag
        .map(|value| ("--theme", value.trim()))
        .or_else(|| {
            env.map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|value| (THEME_ENV, value))
        })
        .or_else(|| {
            config
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|value| ("ui.theme", value))
        });
    match picked {
        None => Ok(Theme::default()),
        Some((source, value)) => Theme::named(value).ok_or_else(|| {
            format!(
                "{source}: unknown theme {value:?}; choose one of {}",
                Theme::names().join(", ")
            )
        }),
    }
}

/// Checks an explicit `--theme` value without reading the environment or config file.
///
/// # Errors
///
/// Returns a message naming `--theme` when the value is not a known theme.
pub fn validate_flag(flag: Option<&str>) -> Result<(), String> {
    if flag.is_none() {
        return Ok(());
    }
    resolve_theme(flag, None, None).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_theme_maps_every_semantic_hue() {
        let theme = Theme::default();
        assert_eq!(theme.name, "ansi");
        assert_eq!(theme.color(Hue::Default), None);
        assert_eq!(theme.color(Hue::Accent), Some(Color::Cyan));
        assert_eq!(theme.color(Hue::Error), Some(Color::Red));
        assert_eq!(theme.color(Hue::Added), Some(Color::Green));
        assert_eq!(theme.color(Hue::Removed), Some(Color::Red));
        assert!(theme.faint(Hue::Muted));
        assert!(theme.faint(Hue::Comment));
        assert!(!theme.faint(Hue::Accent));
        assert_eq!(theme.color(Hue::Border), Some(Color::DarkGrey));
        assert!(!theme.faint(Hue::Border));
        assert!(Theme::named("mono").unwrap().faint(Hue::Border));
    }

    #[test]
    fn diff_backgrounds_follow_the_theme_the_depth_and_the_background() {
        let ansi = Theme::default();
        let nord = Theme::named("nord").unwrap();
        let mono = Theme::named("mono").unwrap();
        let (added, removed) = (Back::Added, Back::Removed);
        let indexed = |n| Some(Color::AnsiValue(n));
        let rgb = |r, g, b| Some(Color::Rgb { r, g, b });
        for (theme, back, colors, light, expected) in [
            (&ansi, Back::None, Colors::Rgb, None, None),
            (&ansi, added, Colors::Basic, None, Some(Color::DarkGreen)),
            (
                &ansi,
                removed,
                Colors::Basic,
                Some(true),
                Some(Color::DarkRed),
            ),
            (&ansi, added, Colors::Rgb, None, rgb(6, 58, 18)),
            (&ansi, removed, Colors::Rgb, Some(false), rgb(88, 14, 14)),
            (&ansi, added, Colors::Rgb, Some(true), rgb(200, 247, 210)),
            (&ansi, added, Colors::Indexed, None, indexed(22)),
            (&ansi, removed, Colors::Indexed, Some(true), indexed(224)),
            (&daylight(), added, Colors::Indexed, None, indexed(194)),
            (&nord, removed, Colors::Indexed, Some(true), indexed(52)),
            (&mono, added, Colors::Rgb, None, None),
        ] {
            assert_eq!(
                theme.background(back, colors, light),
                expected,
                "{} {back:?} {colors:?} {light:?}",
                theme.name
            );
        }
        for name in Theme::names() {
            let theme = Theme::named(name).unwrap();
            assert_ne!(theme.border, Some(Color::White), "{name}");
            assert_ne!(theme.border, Some(Color::Black), "{name}");
        }
    }

    #[test]
    fn code_has_a_colour_of_its_own_where_the_palette_allows_it() {
        let ansi = Theme::default();
        let ink = |colors, light| ansi.ink(Hue::Code, colors, light);
        assert_eq!(ink(Colors::Rgb, Some(false)), Some(Color::AnsiValue(147)));
        assert_eq!(ink(Colors::Indexed, Some(true)), Some(Color::AnsiValue(61)));
        assert_eq!(ink(Colors::Basic, None), ansi.color(Hue::Code));
        let named = daylight();
        assert_eq!(
            named.ink(Hue::Code, Colors::Rgb, Some(true)),
            named.color(Hue::Code)
        );
    }

    #[test]
    fn text_on_a_diff_background_is_readable_whatever_the_terminal_draws_behind_it() {
        let ansi = Theme::default();
        let text = |theme: &Theme, light| theme.color_on_background(Hue::Default, light);
        assert_eq!(text(&ansi, None), Some(Color::AnsiValue(253)));
        assert_eq!(text(&ansi, Some(false)), None);
        assert_eq!(text(&ansi, Some(true)), None);
        assert_eq!(text(&borril(), Some(true)), Some(Color::AnsiValue(253)));
        assert_eq!(text(&daylight(), Some(false)), Some(Color::AnsiValue(235)));
        let keyword = |light| ansi.color_on_background(Hue::Keyword, light);
        assert_eq!(keyword(None), borril().keyword);
        assert_eq!(keyword(Some(true)), daylight().keyword);
    }

    #[test]
    fn every_named_theme_resolves_and_unknown_names_fail() {
        assert_eq!(Theme::names()[0], DEFAULT_THEME);
        for name in Theme::names() {
            let theme = Theme::named(name).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(theme.name, *name);
        }
        assert_eq!(Theme::named("Dracula").unwrap().name, "dracula");
        assert_eq!(Theme::named("default").unwrap().name, "ansi");
        assert!(Theme::named("no-such-theme").is_none());
        for hue in [
            Hue::Default,
            Hue::Muted,
            Hue::Accent,
            Hue::Error,
            Hue::Warn,
            Hue::Success,
            Hue::Added,
            Hue::Removed,
            Hue::Tool,
            Hue::Code,
            Hue::Link,
            Hue::Keyword,
            Hue::String,
            Hue::Comment,
            Hue::Number,
            Hue::Function,
            Hue::Type,
            Hue::Border,
        ] {
            let mono = Theme::named("mono").unwrap();
            assert_eq!(mono.color(hue), None);
        }
        assert_ne!(Theme::named("nord").unwrap(), Theme::default());
    }

    #[test]
    fn ui_config_and_resolution_validate_values_and_precedence() {
        let mut table = Map::new();
        table.insert("theme".into(), Value::String(" Nord ".into()));
        assert_eq!(
            UiConfig::from_table(&table).unwrap().theme.as_deref(),
            Some("nord")
        );
        table.insert("them".into(), Value::String("nord".into()));
        assert!(
            UiConfig::from_table(&table)
                .unwrap_err()
                .contains("ui.them")
        );
        table.remove("them");
        table.insert("theme".into(), Value::String("nope".into()));
        assert!(
            UiConfig::from_table(&table)
                .unwrap_err()
                .contains("ui.theme")
        );
        table.insert("theme".into(), Value::Bool(true));
        assert!(UiConfig::from_table(&table).is_err());

        assert_eq!(
            resolve_theme(Some("dracula"), Some("nord"), Some("ansi"))
                .unwrap()
                .name,
            "dracula"
        );
        assert_eq!(
            resolve_theme(None, Some("gruvbox"), Some("nord"))
                .unwrap()
                .name,
            "gruvbox"
        );
        assert_eq!(
            resolve_theme(None, None, Some("daylight")).unwrap().name,
            "daylight"
        );
        assert_eq!(resolve_theme(None, Some(" "), None).unwrap().name, "ansi");
        assert!(resolve_theme(Some(""), None, None).is_err());
        assert!(
            resolve_theme(None, Some("nope"), None)
                .unwrap_err()
                .starts_with(THEME_ENV)
        );
        assert!(parse_theme_command(" list ").unwrap() == ThemeCommand::List);
        assert!(matches!(
            parse_theme_command("Nord"),
            Ok(ThemeCommand::Select(t)) if t.name == "nord"
        ));
        assert!(parse_theme_command("nope").is_err());
    }
    #[test]
    fn config_ui_names_the_file_and_validate_flag_names_the_flag() {
        let file = borril_runtime::ConfigFile::parse(
            std::path::Path::new("/etc/borril/borril.toml"),
            "[ui]\ntheme = \"nord\"\n",
        )
        .unwrap();
        assert_eq!(config_ui(&file).unwrap().theme.as_deref(), Some("nord"));
        let blank = borril_runtime::ConfigFile::parse(
            std::path::Path::new("/etc/borril/borril.toml"),
            "[ui]\ntheme = \" \"\n",
        )
        .unwrap();
        assert_eq!(config_ui(&blank).unwrap().theme, None);
        let bad = borril_runtime::ConfigFile::parse(
            std::path::Path::new("/etc/borril/borril.toml"),
            "[ui]\nthem = \"nord\"\n",
        )
        .unwrap();
        let err = config_ui(&bad).unwrap_err();
        assert!(err.starts_with("/etc/borril/borril.toml: "), "{err}");
        assert!(err.contains("ui.them"), "{err}");
        assert!(validate_flag(None).is_ok());
        assert!(validate_flag(Some("nord")).is_ok());
        let err = validate_flag(Some("nope")).unwrap_err();
        assert!(err.starts_with("--theme:"), "{err}");
    }
}
