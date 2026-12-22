//! What the terminal can draw: its character set for lines and marks, read from the locale and
//! the compiled terminfo entry, and how many colours it has.

use crate::graphemes::{clusters, columns};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const MAGIC_16: i16 = 0o432;
const MAGIC_32: i16 = 0o1036;
const MAX_COLORS: usize = 13;
const ENTER_ALT_CHARSET: usize = 25;
const EXIT_ALT_CHARSET: usize = 38;
const ACS_CHARS: usize = 146;
const ENA_ACS: usize = 155;

/// The capabilities of a compiled terminfo entry that the interface reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Terminfo {
    /// `colors`: how many colours the terminal has.
    pub colors: Option<u32>,
    /// `smacs`: enters the alternate character set.
    pub smacs: Option<Vec<u8>>,
    /// `rmacs`: leaves the alternate character set.
    pub rmacs: Option<Vec<u8>>,
    /// `acsc`: pairs of a VT100 line-drawing name and the character that draws it.
    pub acsc: Option<Vec<u8>>,
    /// `enacs`: enables the alternate character set, sent once.
    pub enacs: Option<Vec<u8>>,
}

fn read_i16(bytes: &[u8], at: usize) -> Option<i16> {
    Some(i16::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]))
}

fn read_i32(bytes: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_le_bytes([
        *bytes.get(at)?,
        *bytes.get(at + 1)?,
        *bytes.get(at + 2)?,
        *bytes.get(at + 3)?,
    ]))
}

fn without_padding(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'$'
            && raw.get(i + 1) == Some(&b'<')
            && let Some(end) = raw[i..].iter().position(|b| *b == b'>')
        {
            i += end + 1;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

impl Terminfo {
    /// Parses a compiled terminfo entry in the legacy or the 32-bit number format.
    ///
    /// Returns `None` when the bytes are not a terminfo entry. Capabilities the entry does not
    /// define, or cancels, are `None`; padding such as `$<2>` is removed from strings.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let magic = read_i16(bytes, 0)?;
        let number_size = match magic {
            MAGIC_16 => 2,
            MAGIC_32 => 4,
            _ => return None,
        };
        let count = |at: usize| -> Option<usize> { usize::try_from(read_i16(bytes, at)?).ok() };
        let names = count(2)?;
        let bools = count(4)?;
        let numbers = count(6)?;
        let strings = count(8)?;
        let table = count(10)?;
        let mut at = 12 + names + bools;
        if at % 2 == 1 {
            at += 1;
        }
        let numbers_at = at;
        let offsets_at = numbers_at + numbers * number_size;
        let table_at = offsets_at + strings * 2;
        if bytes.len() < table_at + table {
            return None;
        }
        let colors = (MAX_COLORS < numbers)
            .then(|| {
                let at = numbers_at + MAX_COLORS * number_size;
                let value = if number_size == 2 {
                    i32::from(read_i16(bytes, at)?)
                } else {
                    read_i32(bytes, at)?
                };
                u32::try_from(value).ok()
            })
            .flatten();
        let string = |index: usize| -> Option<Vec<u8>> {
            if index >= strings {
                return None;
            }
            let offset = usize::try_from(read_i16(bytes, offsets_at + index * 2)?).ok()?;
            let start = table_at + offset;
            let slice = bytes.get(start..table_at + table)?;
            let end = slice.iter().position(|b| *b == 0)?;
            Some(without_padding(&slice[..end])).filter(|s| !s.is_empty())
        };
        Some(Self {
            colors,
            smacs: string(ENTER_ALT_CHARSET),
            rmacs: string(EXIT_ALT_CHARSET),
            acsc: string(ACS_CHARS),
            enacs: string(ENA_ACS),
        })
    }
}

/// The places a terminfo entry named `term` is looked for, most specific first.
///
/// Follows ncurses: `TERMINFO`, then `~/.terminfo`, then each entry of `TERMINFO_DIRS`, where
/// an empty entry means the system directories, then the system directories. Each directory
/// is tried with the first letter of the name as a subdirectory and with its hexadecimal code,
/// as macOS stores them.
pub fn search_paths(term: &str, var: impl Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    const SYSTEM: [&str; 5] = [
        "/etc/terminfo",
        "/lib/terminfo",
        "/usr/share/terminfo",
        "/usr/lib/terminfo",
        "/usr/share/lib/terminfo",
    ];
    let Some(first) = term.chars().next() else {
        return Vec::new();
    };
    if term.contains('/') || term.starts_with('.') {
        return Vec::new();
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = var("TERMINFO").filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(dir));
    }
    if let Some(home) = var("HOME").filter(|d| !d.is_empty()) {
        dirs.push(Path::new(&home).join(".terminfo"));
    }
    if let Some(list) = var("TERMINFO_DIRS") {
        for entry in list.split(':') {
            if entry.is_empty() {
                dirs.extend(SYSTEM.iter().map(PathBuf::from));
            } else {
                dirs.push(PathBuf::from(entry));
            }
        }
    }
    dirs.extend(SYSTEM.iter().map(PathBuf::from));
    let mut paths = Vec::new();
    for dir in dirs {
        let letter = dir.join(first.to_string()).join(term);
        let hex = dir.join(format!("{:02x}", u32::from(first))).join(term);
        for path in [letter, hex] {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}

/// Reads the compiled terminfo entry for `term`, or `None` when none is found or readable.
pub fn load(term: &str, var: impl Fn(&str) -> Option<String>) -> Option<Terminfo> {
    search_paths(term, var)
        .into_iter()
        .filter_map(|path| std::fs::read(path).ok())
        .find_map(|bytes| Terminfo::parse(&bytes))
}

/// Whether the locale in `LC_ALL`, `LC_CTYPE` or `LANG`, the first one set, uses UTF-8.
///
/// With none of them set, as in many containers, the terminal is taken to use UTF-8.
pub fn locale_is_utf8(var: impl Fn(&str) -> Option<String>) -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(&var)
        .find(|value| !value.is_empty())
        .is_none_or(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("utf-8") || value.contains("utf8")
        })
}

/// The terminal's alternate character set, as its terminfo entry describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Acs {
    enter: Vec<u8>,
    exit: Vec<u8>,
    enable: Option<Vec<u8>>,
    map: HashMap<char, u8>,
}

struct Mark {
    chars: &'static str,
    vt100: Option<u8>,
    ascii: u8,
}

const fn drawn(chars: &'static str, vt100: u8, ascii: u8) -> Mark {
    Mark {
        chars,
        vt100: Some(vt100),
        ascii,
    }
}

const fn typed(chars: &'static str, ascii: u8) -> Mark {
    Mark {
        chars,
        vt100: None,
        ascii,
    }
}

const MARKS: &[Mark] = &[
    drawn("┌╭", b'l', b'+'),
    drawn("┐╮", b'k', b'+'),
    drawn("└╰", b'm', b'+'),
    drawn("⎿", b'm', b'`'),
    drawn("┘╯", b'j', b'+'),
    drawn("─┄╌", b'q', b'-'),
    drawn("│┆╎", b'x', b'|'),
    drawn("┬", b'w', b'+'),
    drawn("┴", b'v', b'+'),
    drawn("├", b't', b'+'),
    drawn("┤", b'u', b'+'),
    drawn("┼", b'n', b'+'),
    drawn("·", b'~', b'.'),
    drawn("●⏺•", b'~', b'*'),
    drawn("◆", b'`', b'*'),
    drawn("≤", b'y', b'<'),
    drawn("≥", b'z', b'>'),
    drawn("≠", b'|', b'#'),
    drawn("←", b',', b'<'),
    drawn("→", b'+', b'>'),
    drawn("↓", b'.', b'v'),
    drawn("↑", b'-', b'^'),
    typed("○", b'o'),
    typed("›↳▸↷", b'>'),
    typed("↶", b'<'),
    typed("…↵␤", b'~'),
    typed("✓", b'+'),
    typed("✗×", b'x'),
    typed("⚠", b'!'),
    typed("⇄", b'='),
    typed("⟲↻", b'@'),
    typed("✎", b'*'),
    typed("⚖", b'%'),
    typed("⋮", b':'),
    typed("–—", b'-'),
    typed("‘’", b'\''),
    typed("“”", b'"'),
    typed("\u{a0}", b' '),
];

impl Acs {
    /// Builds the character set from `smacs`, `rmacs`, `acsc` and `enacs`, or `None` when the
    /// entry lacks any of the first three.
    pub fn from_terminfo(info: &Terminfo) -> Option<Self> {
        let enter = info.smacs.clone()?;
        let exit = info.rmacs.clone()?;
        let pairs = info.acsc.as_ref()?.as_chunks::<2>().0;
        let mut map = HashMap::new();
        for mark in MARKS {
            let byte = pairs
                .iter()
                .rev()
                .find(|[name, _]| Some(*name) == mark.vt100)
                .map(|[_, byte]| *byte);
            if let Some(byte) = byte {
                map.extend(mark.chars.chars().map(|c| (c, byte)));
            }
        }
        if map.is_empty() {
            return None;
        }
        Some(Self {
            enter,
            exit,
            enable: info.enacs.clone(),
            map,
        })
    }

    fn encode(&self, text: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len());
        let mut alternate = false;
        for cluster in clusters(text) {
            let line = cluster.chars().next().and_then(|c| self.map.get(&c));
            if line.is_some() != alternate {
                out.extend_from_slice(if alternate { &self.exit } else { &self.enter });
                alternate = !alternate;
            }
            match line {
                Some(byte) => out.push(*byte),
                None => push_ascii(&mut out, cluster),
            }
        }
        if alternate {
            out.extend_from_slice(&self.exit);
        }
        out
    }
}

/// How the interface draws lines, marks and text the terminal's locale cannot show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Charset {
    /// A UTF-8 locale: everything is drawn as it is.
    #[default]
    Unicode,
    /// No UTF-8, but the terminal has an alternate character set for line drawing.
    Acs(Acs),
    /// Neither: lines become `+`, `-` and `|`, and other characters plain ASCII.
    Ascii,
}

fn ascii_for(c: char) -> Option<u8> {
    if c.is_ascii() {
        return Some(c as u8);
    }
    MARKS
        .iter()
        .find(|mark| mark.chars.contains(c))
        .map(|mark| mark.ascii)
}

impl Charset {
    /// The character set for a terminal: Unicode in a UTF-8 locale, else its alternate
    /// character set when terminfo describes one, else ASCII.
    pub fn detect(utf8: bool, info: Option<&Terminfo>) -> Self {
        if utf8 {
            return Self::Unicode;
        }
        match info.and_then(Acs::from_terminfo) {
            Some(acs) => Self::Acs(acs),
            None => Self::Ascii,
        }
    }

    /// The bytes to send once after entering the full-screen view, such as `enacs`.
    pub fn setup(&self) -> Vec<u8> {
        match self {
            Self::Acs(acs) => acs.enable.clone().unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// Encodes `text` for the terminal, keeping every character's width.
    ///
    /// Unicode passes through. Otherwise line-drawing characters the alternate set has are
    /// wrapped in `smacs` and `rmacs`, other known marks become one ASCII character, any other
    /// non-ASCII character becomes `?` for each column it takes, and marks that combine with a
    /// character are dropped.
    pub fn encode(&self, text: &str) -> Vec<u8> {
        match self {
            Self::Unicode => text.as_bytes().to_vec(),
            Self::Acs(acs) => acs.encode(text),
            Self::Ascii => encode_ascii(text),
        }
    }

    /// Encodes text the alternate set cannot be switched on for, such as a window title.
    pub fn encode_title(&self, text: &str) -> Vec<u8> {
        match self {
            Self::Unicode => text.as_bytes().to_vec(),
            Self::Acs(_) | Self::Ascii => encode_ascii(text),
        }
    }
}

fn encode_ascii(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for cluster in clusters(text) {
        push_ascii(&mut out, cluster);
    }
    out
}

fn push_ascii(out: &mut Vec<u8>, cluster: &str) {
    if cluster.len() == 1 {
        out.extend_from_slice(cluster.as_bytes());
        return;
    }
    let columns = columns(cluster);
    match cluster.chars().next().and_then(ascii_for) {
        Some(byte) if columns > 0 => {
            out.push(byte);
            out.extend(std::iter::repeat_n(b' ', columns - 1));
        }
        _ => out.extend(std::iter::repeat_n(b'?', columns)),
    }
}

/// How many colours a terminal has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colors {
    /// The sixteen basic colours, or fewer.
    Basic,
    /// The 256-colour palette.
    Indexed,
    /// Any colour, given as red, green and blue.
    Rgb,
}

/// What the terminal can show: its character set, its colour depth and its background.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// How lines and marks are drawn.
    pub charset: Charset,
    /// How many colours there are.
    pub colors: Colors,
    /// Whether the background is light, dark, or unknown, from `COLORFGBG`.
    pub light: Option<bool>,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            charset: Charset::Unicode,
            colors: Colors::Indexed,
            light: None,
        }
    }
}

fn light_background(colorfgbg: &str) -> Option<bool> {
    let background: u8 = colorfgbg.rsplit(';').next()?.trim().parse().ok()?;
    Some(matches!(background, 7 | 9..=15))
}

impl Capabilities {
    /// Reads the capabilities through `var` and the terminfo entry `load` finds for `TERM`.
    pub fn detect(
        var: impl Fn(&str) -> Option<String>,
        load: impl Fn(&str) -> Option<Terminfo>,
    ) -> Self {
        let term = var("TERM").unwrap_or_default();
        let info = (!term.is_empty()).then(|| load(&term)).flatten();
        let truecolor = var("COLORTERM")
            .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "truecolor" | "24bit"));
        let known = info.as_ref().and_then(|info| info.colors);
        let colors = if truecolor {
            Colors::Rgb
        } else if term.contains("256color") || known.is_some_and(|n| n >= 256) {
            Colors::Indexed
        } else {
            Colors::Basic
        };
        Self {
            charset: Charset::detect(locale_is_utf8(&var), info.as_ref()),
            colors,
            light: var("COLORFGBG").as_deref().and_then(light_background),
        }
    }

    /// The capabilities of this process's terminal.
    pub fn current() -> Self {
        let var = |name: &str| std::env::var(name).ok();
        Self::detect(var, |term| load(term, var))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(magic: i16, colors: i32, strings: &[(usize, &[u8])]) -> Vec<u8> {
        let names = b"vt100|test\0";
        let bools = 3usize;
        let numbers = 15usize;
        let count = strings.iter().map(|(i, _)| i + 1).max().unwrap_or(0);
        let mut table = Vec::new();
        let mut offsets = vec![-1i16; count];
        for (index, value) in strings {
            offsets[*index] = table.len() as i16;
            table.extend_from_slice(value);
            table.push(0);
        }
        let mut out = Vec::new();
        for v in [
            magic,
            names.len() as i16,
            bools as i16,
            numbers as i16,
            count as i16,
            table.len() as i16,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(names);
        out.extend(std::iter::repeat_n(1u8, bools));
        if out.len() % 2 == 1 {
            out.push(0);
        }
        for i in 0..numbers {
            let value = if i == MAX_COLORS { colors } else { -1 };
            if magic == MAGIC_16 {
                out.extend_from_slice(&(value as i16).to_le_bytes());
            } else {
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
        for offset in offsets {
            out.extend_from_slice(&offset.to_le_bytes());
        }
        out.extend_from_slice(&table);
        out
    }

    fn vt100() -> Terminfo {
        Terminfo::parse(&entry(
            MAGIC_16,
            8,
            &[
                (ENTER_ALT_CHARSET, b"\x1b(0$<2>"),
                (EXIT_ALT_CHARSET, b"\x1b(B"),
                (
                    ACS_CHARS,
                    b"``aaffggjjkkllmmnnooppqqrrssttuuvvwwxxyyzz{{||}}~~",
                ),
                (ENA_ACS, b"\x1b)0"),
            ],
        ))
        .unwrap()
    }

    #[test]
    fn both_entry_formats_parse_and_padding_is_removed() {
        let info = vt100();
        assert_eq!(info.colors, Some(8));
        assert_eq!(info.smacs.as_deref(), Some(&b"\x1b(0"[..]));
        assert_eq!(info.rmacs.as_deref(), Some(&b"\x1b(B"[..]));
        assert_eq!(info.enacs.as_deref(), Some(&b"\x1b)0"[..]));
        let wide = Terminfo::parse(&entry(MAGIC_32, 16_777_216, &[(EXIT_ALT_CHARSET, b"x")]));
        let wide = wide.unwrap();
        assert_eq!(wide.colors, Some(16_777_216));
        assert_eq!(wide.smacs, None);
        assert_eq!(wide.rmacs.as_deref(), Some(&b"x"[..]));
        assert_eq!(Terminfo::parse(b"not terminfo"), None);
        assert_eq!(Terminfo::parse(&entry(MAGIC_16, 8, &[])[..20]), None);
    }

    #[test]
    fn the_system_entry_for_xterm_has_an_alternate_character_set() {
        let var = |name: &str| std::env::var(name).ok();
        let Some(info) = load("xterm", var) else {
            return;
        };
        assert!(info.smacs.is_some() && info.rmacs.is_some() && info.acsc.is_some());
        assert!(matches!(
            Charset::detect(false, Some(&info)),
            Charset::Acs(_)
        ));
    }

    #[test]
    fn every_mark_the_interface_draws_has_an_ascii_form() {
        let marks = "●○⏺⎿›↳▸↷↶…↵␤✓✗×⚠⇄⟲↻✎⚖⋮·•←→↓↑";
        let drawn = String::from_utf8(Charset::Ascii.encode(marks)).unwrap();
        assert!(!drawn.contains('?'), "{drawn}");
    }

    #[test]
    fn acs_wraps_line_drawing_in_smacs_and_rmacs() {
        let charset = Charset::detect(false, Some(&vt100()));
        assert_eq!(charset.setup(), b"\x1b)0");
        assert_eq!(
            charset.encode("┌──┬─┐ ada"),
            b"\x1b(0lqqwqk\x1b(B ada".to_vec()
        );
        assert_eq!(
            charset.encode("│ a : b │"),
            b"\x1b(0x\x1b(B a : b \x1b(0x\x1b(B".to_vec()
        );
        assert_eq!(
            charset.encode("● ○ › … ✓ 日"),
            b"\x1b(0~\x1b(B o > ~ + ??".to_vec()
        );
        assert_eq!(charset.encode("e\u{301}"), b"e".to_vec());
    }

    #[test]
    fn without_acs_lines_fall_back_to_ascii() {
        let mut info = vt100();
        info.acsc = None;
        let charset = Charset::detect(false, Some(&info));
        assert_eq!(charset, Charset::Ascii);
        assert_eq!(charset.encode("┌──┬─┐"), b"+--+-+".to_vec());
        assert_eq!(charset.encode("│ ● ○ │"), b"| * o |".to_vec());
        assert_eq!(Charset::detect(false, None), Charset::Ascii);
        assert_eq!(Charset::detect(true, None).encode("┌─"), "┌─".as_bytes());
        let acs = Charset::detect(false, Some(&vt100()));
        assert_eq!(acs.encode_title("a · b"), b"a . b".to_vec());
        assert_eq!(Charset::Unicode.encode_title("a · b"), "a · b".as_bytes());
    }

    #[test]
    fn every_charset_keeps_the_width_the_layout_measured() {
        let text = "▸ “quoted” ⚠\u{fe0f} ❤\u{fe0f} 👨\u{200d}👩\u{200d}👧 cafe\u{301} 🇳🇴│";
        assert_eq!(
            Charset::Ascii.encode(text),
            b"> \"quoted\" !  ?? ?? cafe ??|".to_vec()
        );
        assert_eq!(
            Charset::Ascii.encode(text).len(),
            crate::graphemes::width(text)
        );
    }

    #[test]
    fn locale_colours_and_background_are_read_from_the_environment() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert!(locale_is_utf8(env(&[("LANG", "en_US.UTF-8")])));
        assert!(locale_is_utf8(env(&[("LC_ALL", "C.utf8"), ("LANG", "C")])));
        assert!(!locale_is_utf8(env(&[
            ("LC_ALL", "C"),
            ("LANG", "en_US.UTF-8")
        ])));
        assert!(locale_is_utf8(env(&[])));
        let none = |_: &str| None::<String>;
        let caps = Capabilities::detect(
            env(&[("TERM", "xterm-256color"), ("LANG", "en_US.UTF-8")]),
            |_| None,
        );
        assert_eq!(caps.colors, Colors::Indexed);
        assert!(caps.charset == Charset::Unicode && caps.light.is_none());
        let caps = Capabilities::detect(
            env(&[("TERM", "xterm-ghostty"), ("COLORTERM", "truecolor")]),
            |_| None,
        );
        assert_eq!(caps.colors, Colors::Rgb);
        let caps = Capabilities::detect(
            env(&[("TERM", "vt100"), ("LANG", "C"), ("COLORFGBG", "0;15")]),
            |_| Some(vt100()),
        );
        assert_eq!(caps.colors, Colors::Basic);
        assert!(matches!(caps.charset, Charset::Acs(_)));
        assert_eq!(caps.light, Some(true));
        assert_eq!(light_background("15;default;0"), Some(false));
        assert!(search_paths("../x", none).is_empty());
        let paths = search_paths("xterm", env(&[("TERMINFO", "/t")]));
        assert_eq!(paths[0], PathBuf::from("/t/x/xterm"));
        assert_eq!(paths[1], PathBuf::from("/t/78/xterm"));
    }
}
