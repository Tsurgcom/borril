//! Named colours of the interface, so the look can change in one place.

use crossterm::style::Color;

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
    /// Inline code and unhighlighted code blocks.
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
        }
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
/// a dark or a light background, so text stays readable on both.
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
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            name: "ansi",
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
        }
    }
}

impl Theme {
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
        }
    }

    /// Whether `hue` is drawn faint, as muted text and comments are.
    pub fn faint(&self, hue: Hue) -> bool {
        matches!(hue, Hue::Muted | Hue::Comment)
    }
}
