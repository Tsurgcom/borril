mod chrome;
mod drawing;
mod scrolling;
mod selection;
mod wide;

use super::full::{BEGIN_SYNC, END_SYNC, Frame};
use super::input_box::input_box;
use super::line::row_width;
use super::plain::input_row;
use super::scrollback::{HISTORY_DROP, HISTORY_LINES};
use super::*;
use crate::terminal::{ENTER_FULL_SCREEN, LEAVE_FULL_SCREEN};
use crate::terminfo::{Charset, Colors, Terminfo};
use crate::theme::{Back, Hue, Style};

fn live(prompt: &str, input: &str, cursor: usize) -> Live {
    Live {
        prompt: prompt.into(),
        name: "ada".into(),
        input: input.into(),
        cursor,
        ..Live::default()
    }
}

fn texts(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .map(|r| r.iter().map(|s| s.text.as_str()).collect::<String>())
        .collect()
}

fn wrap(line: &Line, cols: usize) -> Vec<Row> {
    super::wrap::wrap(line, cols)
        .into_iter()
        .map(|row| row.spans)
        .collect()
}

fn rich(out: &mut Vec<u8>, cols: usize, rows: usize) -> Screen<&mut Vec<u8>> {
    Screen::new(out, cols, rows, Output::Full, Theme::default())
}

fn plain(out: &mut Vec<u8>, cols: usize) -> Screen<&mut Vec<u8>> {
    Screen::new(out, cols, 20, Output::Plain, Theme::default())
}

fn compose(screen: &mut Screen<&mut Vec<u8>>) -> Frame {
    let (cols, rows) = (screen.cols, screen.rows);
    match &mut screen.view {
        View::Full(full) => full.compose(&screen.live, cols, rows),
        View::Plain(_) => panic!("plain output composes no frame"),
    }
}

fn screen_text(screen: &mut Screen<&mut Vec<u8>>) -> Vec<String> {
    texts(&compose(screen).rows)
        .into_iter()
        .map(|r| r.trim_end().to_string())
        .collect()
}

fn lines(texts: &[&str]) -> Vec<Line> {
    texts.iter().map(|t| Line::new(*t, Tone::Plain)).collect()
}

fn block(texts: &[&str]) -> Block {
    Block {
        lines: lines(texts),
        ..Block::default()
    }
}

fn numbered(n: usize) -> Vec<Line> {
    (0..n)
        .map(|i| Line::new(format!("line {i}"), Tone::Plain))
        .collect()
}
