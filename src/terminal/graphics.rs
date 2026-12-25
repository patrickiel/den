//! Pictures in the terminal: the Kitty graphics protocol.
//!
//! A program sends `ESC _ G <keys> ; <base64> ESC \` (an APC sequence, which
//! the parser would drop). `Splitter` takes these out of the output, so each
//! is run where it stands: with the cursor where the text before it left it.
//! Images are kept per terminal, decoded once; a placement shows one in a
//! rectangle of cells.
//!
//! A placement goes where its cells go. Each cell it covers carries a tag in
//! its hyperlink (`den-image:<placement>:<column>:<row>`, never shown as a
//! link): the picture scrolls with the text, into the history and out of it,
//! is reflowed with it, and goes with the text that is erased or written over
//! it. Painting looks the tags up in the cells it draws (`element.rs`).
//!
//! A virtual placement (`U=1`, as Claude Code sends) shows nowhere itself: the
//! program writes `PLACEHOLDER` characters, whose colour names the image and
//! whose combining marks the cell of it. `Placeholders` finds those on the
//! screen, and only they show the picture: text written over some of them
//! covers that part.
//!
//! Supported: transmission in one piece or in chunks, inline, from a file, a
//! temporary file or (on Linux) shared memory; PNG, RGB and RGBA, zlib
//! compressed or not; placement at the cursor with a source rectangle, a size
//! in cells, an offset in the first cell and a z-index; deletion by any of
//! the criteria; queries; Unicode placeholders. Not supported: animation and
//! placements relative to others.

use std::{
    collections::HashMap,
    io::Read as _,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use alacritty_terminal::{
    Term,
    event::EventListener,
    grid::Dimensions,
    index::{Column, Line},
    term::cell::{Cell, Hyperlink},
    vte::ansi::{Color, Processor},
};
use base64::Engine as _;
use gpui_kit::RenderImage;

/// What a tag's hyperlink starts with.
const TAG: &str = "den-image:";
/// The most decoded pixel data a terminal keeps, as kitty does.
const QUOTA: usize = 320 << 20;
/// The most a command may carry, encoded.
const MAX_COMMAND: usize = 400 << 20;
/// The widest and tallest image taken.
const MAX_SIDE: u32 = 10_000;
/// The most cells a placement spans either way.
const MAX_CELLS: u32 = 1_000;
/// Placements are let go of past this many when their cells are gone.
const PLACEMENTS: usize = 256;

/// The character that stands for a cell of a picture.
pub const PLACEHOLDER: char = '\u{10EEEE}';
/// The combining marks that number a placeholder's row, its column and the
/// top byte of its image's id, in order: the first is 0. (The protocol's
/// `rowcolumn-diacritics.txt`, as first and last of each run.)
#[rustfmt::skip]
const MARKS: [(u32, u32); 86] = [
    (0x305, 0x305), (0x30d, 0x30e), (0x310, 0x310), (0x312, 0x312),
    (0x33d, 0x33f), (0x346, 0x346), (0x34a, 0x34c), (0x350, 0x352),
    (0x357, 0x357), (0x35b, 0x35b), (0x363, 0x36f), (0x483, 0x487),
    (0x592, 0x595), (0x597, 0x599), (0x59c, 0x5a1), (0x5a8, 0x5a9),
    (0x5ab, 0x5ac), (0x5af, 0x5af), (0x5c4, 0x5c4), (0x610, 0x617),
    (0x657, 0x65b), (0x65d, 0x65e), (0x6d6, 0x6dc), (0x6df, 0x6e2),
    (0x6e4, 0x6e4), (0x6e7, 0x6e8), (0x6eb, 0x6ec), (0x730, 0x730),
    (0x732, 0x733), (0x735, 0x736), (0x73a, 0x73a), (0x73d, 0x73d),
    (0x73f, 0x741), (0x743, 0x743), (0x745, 0x745), (0x747, 0x747),
    (0x749, 0x74a), (0x7eb, 0x7f1), (0x7f3, 0x7f3), (0x816, 0x819),
    (0x81b, 0x823), (0x825, 0x827), (0x829, 0x82d), (0x951, 0x951),
    (0x953, 0x954), (0xf82, 0xf83), (0xf86, 0xf87), (0x135d, 0x135f),
    (0x17dd, 0x17dd), (0x193a, 0x193a), (0x1a17, 0x1a17), (0x1a75, 0x1a7c),
    (0x1b6b, 0x1b6b), (0x1b6d, 0x1b73), (0x1cd0, 0x1cd2), (0x1cda, 0x1cdb),
    (0x1ce0, 0x1ce0), (0x1dc0, 0x1dc1), (0x1dc3, 0x1dc9), (0x1dcb, 0x1dcc),
    (0x1dd1, 0x1de6), (0x1dfe, 0x1dfe), (0x20d0, 0x20d1), (0x20d4, 0x20d7),
    (0x20db, 0x20dc), (0x20e1, 0x20e1), (0x20e7, 0x20e7), (0x20e9, 0x20e9),
    (0x20f0, 0x20f0), (0x2cef, 0x2cf1), (0x2de0, 0x2dff), (0xa66f, 0xa66f),
    (0xa67c, 0xa67d), (0xa6f0, 0xa6f1), (0xa8e0, 0xa8f1), (0xaab0, 0xaab0),
    (0xaab2, 0xaab3), (0xaab7, 0xaab8), (0xaabe, 0xaabf), (0xaac1, 0xaac1),
    (0xfe20, 0xfe26), (0x10a0f, 0x10a0f), (0x10a38, 0x10a38), (0x1d185, 0x1d189),
    (0x1d1aa, 0x1d1ad), (0x1d242, 0x1d244),
];

/// A piece of output: text for the parser, or what den answers itself.
#[derive(Debug, PartialEq, Eq)]
pub enum Piece<'a> {
    Text(&'a [u8]),
    /// A graphics command's body: its keys, `;` and its payload.
    Graphics(&'a [u8]),
    /// `CSI 16 t`: the size of a cell in pixels.
    CellSize,
    /// `CSI > q` (XTVERSION): the terminal's name and version. Claude Code asks
    /// for the cell size, and draws in synchronized updates, once it knows.
    Version,
}

/// Takes graphics commands (and the questions in `ASKS`, which the parser
/// does not answer) out of the output, across reads that split them.
#[derive(Default)]
pub struct Splitter {
    /// The end of the last read, when it could be the start of a sequence.
    carry: Vec<u8>,
    /// Inside a graphics command: its body so far.
    command: Option<Vec<u8>>,
    /// The command is too long: dropped when it ends.
    overflow: bool,
}

const APC: &[u8] = b"\x1b_G";
const ASKS: [(&[u8], Piece<'static>); 3] = [
    (b"\x1b[16t", Piece::CellSize),
    (b"\x1b[>q", Piece::Version),
    (b"\x1b[>0q", Piece::Version),
];

impl Splitter {
    pub fn split(&mut self, input: &[u8], each: &mut dyn FnMut(Piece<'_>)) {
        let joined;
        let data: &[u8] = if self.carry.is_empty() {
            input
        } else {
            joined = [std::mem::take(&mut self.carry).as_slice(), input].concat();
            &joined
        };
        let mut at = 0;
        if self.command.is_some() && !self.finish(data, &mut at, each) {
            return;
        }
        let mut text = at;
        while let Some(found) = data[at..].iter().position(|&b| b == 0x1b) {
            let esc = at + found;
            let rest = &data[esc..];
            let flush = |each: &mut dyn FnMut(Piece<'_>)| {
                if esc > text {
                    each(Piece::Text(&data[text..esc]));
                }
            };
            if rest.starts_with(APC) {
                flush(each);
                at = esc + APC.len();
                self.command = Some(Vec::new());
                if !self.finish(data, &mut at, each) {
                    return;
                }
                text = at;
            } else if let Some((ask, piece)) =
                ASKS.into_iter().find(|(ask, _)| rest.starts_with(ask))
            {
                flush(each);
                each(piece);
                at = esc + ask.len();
                text = at;
            } else if APC.starts_with(rest) || ASKS.iter().any(|(ask, _)| ask.starts_with(rest)) {
                // The read ends on what may be the start of one.
                flush(each);
                self.carry = rest.to_vec();
                return;
            } else {
                at = esc + 1;
            }
        }
        if data.len() > text {
            each(Piece::Text(&data[text..]));
        }
    }

    /// Read the rest of a command from `at`: `true` once it ended (run or
    /// dropped), `false` when the data ran out first.
    fn finish(&mut self, data: &[u8], at: &mut usize, each: &mut dyn FnMut(Piece<'_>)) -> bool {
        let Some(body) = &mut self.command else {
            return true;
        };
        let rest = &data[*at..];
        let end = rest.iter().position(|&b| b == 0x1b);
        let part = &rest[..end.unwrap_or(rest.len())];
        if body.len() + part.len() > MAX_COMMAND {
            self.overflow = true;
            body.clear();
        } else if !self.overflow {
            body.extend_from_slice(part);
        }
        let Some(end) = end else {
            *at = data.len();
            return false;
        };
        let esc = *at + end;
        match data.get(esc + 1) {
            None => {
                self.carry = vec![0x1b];
                *at = data.len();
                false
            }
            Some(b'\\') => {
                let body = self.command.take().unwrap_or_default();
                if !std::mem::take(&mut self.overflow) {
                    each(Piece::Graphics(&body));
                }
                *at = esc + 2;
                true
            }
            // Another sequence cuts the command off: it is dropped.
            Some(_) => {
                self.command = None;
                self.overflow = false;
                *at = esc;
                true
            }
        }
    }
}

/// A command's keys, with the protocol's defaults.
#[derive(Clone, Debug, PartialEq)]
struct Command {
    action: u8,
    quiet: u8,
    format: u32,
    medium: u8,
    zlib: bool,
    /// `s`, `v`: the pixel size of raw data.
    width: u32,
    height: u32,
    /// `S`, `O`: how much of a file to read, from where.
    size: u64,
    offset: u64,
    id: u32,
    number: u32,
    placement: u32,
    more: bool,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    cols: u32,
    rows: u32,
    cell_x: u32,
    cell_y: u32,
    z: i32,
    keep_cursor: bool,
    unicode: bool,
    delete: u8,
    /// Which keys were given.
    keys: Vec<u8>,
}

impl Default for Command {
    fn default() -> Self {
        Self {
            action: b't',
            quiet: 0,
            format: 32,
            medium: b'd',
            zlib: false,
            width: 0,
            height: 0,
            size: 0,
            offset: 0,
            id: 0,
            number: 0,
            placement: 0,
            more: false,
            x: 0,
            y: 0,
            w: 0,
            h: 0,
            cols: 0,
            rows: 0,
            cell_x: 0,
            cell_y: 0,
            z: 0,
            keep_cursor: false,
            unicode: false,
            delete: b'a',
            keys: Vec::new(),
        }
    }
}

/// `a=T,i=1;AAAA` into its keys and its (still encoded) payload.
fn parse(body: &[u8]) -> (Command, &[u8]) {
    let (head, payload) = match body.iter().position(|&b| b == b';') {
        Some(i) => (&body[..i], &body[i + 1..]),
        None => (body, &body[body.len()..]),
    };
    let mut command = Command::default();
    for pair in head.split(|&b| b == b',') {
        let [key, b'=', value @ ..] = pair else {
            continue;
        };
        let text = std::str::from_utf8(value).unwrap_or("");
        let number = || text.parse::<u64>().unwrap_or(0);
        let small = || number().min(u32::MAX as u64) as u32;
        let letter = value.first().copied().unwrap_or(0);
        match key {
            b'a' => command.action = letter,
            b'q' => command.quiet = small().min(2) as u8,
            b'f' => command.format = small(),
            b't' => command.medium = letter,
            b'o' => command.zlib = letter == b'z',
            b's' => command.width = small(),
            b'v' => command.height = small(),
            b'S' => command.size = number(),
            b'O' => command.offset = number(),
            b'i' => command.id = small(),
            b'I' => command.number = small(),
            b'p' => command.placement = small(),
            b'm' => command.more = number() == 1,
            b'x' => command.x = small(),
            b'y' => command.y = small(),
            b'w' => command.w = small(),
            b'h' => command.h = small(),
            b'c' => command.cols = small(),
            b'r' => command.rows = small(),
            b'X' => command.cell_x = small(),
            b'Y' => command.cell_y = small(),
            b'z' => command.z = text.parse().unwrap_or(0),
            b'C' => command.keep_cursor = number() == 1,
            b'U' => command.unicode = number() == 1,
            b'd' => command.delete = letter,
            _ => continue,
        }
        command.keys.push(*key);
    }
    (command, payload)
}

/// Where the files a program names are: on this machine, in a WSL
/// distribution (by its Linux path), or out of reach (on a server).
#[derive(Clone, Debug)]
pub enum Files {
    Local,
    Wsl(Option<String>),
    None,
}

/// What a command needs to know about the view.
pub struct Env {
    /// A cell's size in pixels, as den reports it to programs.
    pub cell: (f32, f32),
    pub files: Files,
}

/// What a command leaves to do: an answer for the program, pictures to free.
#[derive(Default)]
pub struct Outcome {
    pub reply: Option<String>,
    pub dropped: Vec<Arc<RenderImage>>,
}

struct Image {
    number: u32,
    width: u32,
    height: u32,
    /// BGRA, as gpui draws it.
    render: Arc<RenderImage>,
    used: u64,
}

pub struct Placement {
    image: u32,
    id: u32,
    pub cols: u32,
    pub rows: u32,
    /// Pixels from the top left of the first cell.
    pub offset: (u32, u32),
    pub z: i32,
    /// Drawn on the alternate screen.
    alt: bool,
    /// Virtual: shown where placeholders are, not in tagged cells.
    unicode: bool,
    /// The picture: the image, or the part of it the source names.
    pub render: Arc<RenderImage>,
}

impl Placement {
    /// Where a virtual placement's picture goes in its cells, `cell` pixels
    /// each: as large as fits with its shape kept, in the middle. The left,
    /// top, width and height.
    pub fn fitted(&self, cell: (f32, f32)) -> (f32, f32, f32, f32) {
        let area = (self.cols as f32 * cell.0, self.rows as f32 * cell.1);
        let size = self.render.size(0);
        let (w, h) = (size.width.0.max(1) as f32, size.height.0.max(1) as f32);
        let scale = (area.0 / w).min(area.1 / h);
        let (w, h) = (w * scale, h * scale);
        ((area.0 - w) / 2., (area.1 - h) / 2., w, h)
    }
}

/// A rectangle of the screen's cells that shows part of a picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub image: u32,
    /// The placement's id, 0 for any the image has.
    pub placement: u32,
    /// The screen row and column of the picture's first cell, which may be
    /// off the screen or covered.
    pub start: (i32, i32),
    pub rows: Range<usize>,
    pub cols: Range<usize>,
}

/// A placeholder, for the one to its right to go on from.
struct Left {
    at: (usize, usize),
    colors: (Color, Option<Color>),
    row: u32,
    col: u32,
    high: u32,
}

/// Finds the pictures in the placeholders on the screen.
#[derive(Default)]
pub struct Placeholders {
    left: Option<Left>,
    /// Neighbours in a row, a row at a time.
    runs: Vec<Shown>,
}

impl Placeholders {
    /// The next placeholder, at a screen row and column: rows from the top,
    /// each from the left.
    pub fn push(&mut self, row: usize, col: usize, cell: &Cell) {
        let colors = (cell.fg, cell.underline_color());
        let left = self
            .left
            .take()
            .filter(|left| left.at == (row, col.wrapping_sub(1)) && left.colors == colors);
        let mut marks = cell
            .zerowidth()
            .unwrap_or(&[])
            .iter()
            .map_while(|c| mark(*c));
        // What a cell does not say follows from the one to its left.
        let (y, x, high) = match (marks.next(), marks.next(), marks.next(), left) {
            (None, _, _, Some(left)) => (left.row, left.col + 1, left.high),
            (Some(y), None, _, Some(left)) if left.row == y => (y, left.col + 1, left.high),
            (Some(y), Some(x), None, Some(left)) if (left.row, left.col + 1) == (y, x) => {
                (y, x, left.high)
            }
            (y, x, high, _) => (y.unwrap_or(0), x.unwrap_or(0), high.unwrap_or(0)),
        };
        self.left = Some(Left {
            at: (row, col),
            colors,
            row: y,
            col: x,
            high,
        });
        let shown = Shown {
            image: high << 24 | number(cell.fg),
            placement: colors.1.map_or(0, number),
            start: (row as i32 - y as i32, col as i32 - x as i32),
            rows: row..row + 1,
            cols: col..col + 1,
        };
        match self.runs.last_mut() {
            Some(run)
                if run.cols.end == col
                    && (Shown {
                        cols: run.cols.clone(),
                        ..shown.clone()
                    }) == *run =>
            {
                run.cols.end += 1;
            }
            _ => self.runs.push(shown),
        }
    }

    /// The rectangles they make: rows that go on from the one above are one.
    pub fn finish(self) -> Vec<Shown> {
        let mut found: Vec<Shown> = Vec::new();
        let mut last = HashMap::new();
        for run in self.runs {
            let key = (run.image, run.placement, run.start, run.cols.clone());
            let above = last.get(&key).copied();
            match above.map(|i: usize| &mut found[i]) {
                Some(above) if above.rows.end == run.rows.start => above.rows.end = run.rows.end,
                _ => {
                    last.insert(key, found.len());
                    found.push(run);
                }
            }
        }
        found
    }
}

/// The number a placeholder's combining mark stands for.
fn mark(c: char) -> Option<u32> {
    let c = c as u32;
    let mut before = 0;
    for (first, last) in MARKS {
        if c < first {
            return None;
        }
        if c <= last {
            return Some(before + c - first);
        }
        before += last - first + 1;
    }
    None
}

/// The number a colour stands for: 24 bits, or its place in the palette.
fn number(color: Color) -> u32 {
    match color {
        Color::Spec(rgb) => u32::from_be_bytes([0, rgb.r, rgb.g, rgb.b]),
        Color::Indexed(index) => index as u32,
        // Past the palette are the default colours, which name nothing.
        Color::Named(name) if (name as u32) < 16 => name as u32,
        Color::Named(_) => 0,
    }
}

/// Text read off the screen, with spaces for the placeholders in it (none at
/// the end of a line).
pub fn without_placeholders(text: String) -> String {
    if !text.contains(PLACEHOLDER) {
        return text;
    }
    let clean = |line: &str| {
        let mut out = String::with_capacity(line.len());
        let mut marks = 0;
        for c in line.chars() {
            if c == PLACEHOLDER {
                marks = 3;
                out.push(' ');
            } else if marks > 0 && mark(c).is_some() {
                marks -= 1;
            } else {
                marks = 0;
                out.push(c);
            }
        }
        out.truncate(out.trim_end().len());
        out
    };
    text.split('\n')
        .map(|line| match line.contains(PLACEHOLDER) {
            true => clean(line),
            false => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A transmission arriving in chunks.
struct Loading {
    command: Command,
    data: Vec<u8>,
    /// Encoded text not yet a whole group of four.
    pending: Vec<u8>,
    failed: Option<String>,
}

#[derive(Default)]
pub struct Graphics {
    pub splitter: Splitter,
    images: HashMap<u32, Image>,
    placements: HashMap<u64, Placement>,
    loading: Option<Loading>,
    next_placement: u64,
    /// For images sent with a number only.
    next_id: u32,
    used: u64,
    /// How many placements make the next look for the gone ones: twice as
    /// many as were left by the last, so the history is not read for each.
    collect_at: usize,
}

fn engine() -> base64::engine::GeneralPurpose {
    base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    )
}

/// The placement and the cell of it that a cell's tag names.
pub fn tag_of(cell: &Cell) -> Option<(u64, u32, u32)> {
    let link = cell.hyperlink()?;
    let mut parts = link.uri().strip_prefix(TAG)?.split(':');
    let mut next = || parts.next()?.parse::<u64>().ok();
    Some((next()?, next()? as u32, next()? as u32))
}

/// A hyperlink den put on a cell to carry a picture: not a link.
pub fn is_tag(uri: &str) -> bool {
    uri.starts_with(TAG)
}

impl Graphics {
    pub fn placement(&self, key: u64) -> Option<&Placement> {
        self.placements.get(&key)
    }

    /// The virtual placement a placeholder names; with no `id`, any the image has.
    pub fn virtual_placement(&self, image: u32, id: u32) -> Option<&Placement> {
        self.placements
            .values()
            .filter(|p| p.unicode && p.image == image && (id == 0 || p.id == id))
            .min_by_key(|p| p.id)
    }

    /// Everything goes: the terminal was reset.
    pub fn clear(&mut self) -> Vec<Arc<RenderImage>> {
        self.loading = None;
        self.placements.clear();
        self.images.drain().map(|(_, image)| image.render).collect()
    }

    /// Run the command in `body`, at the cursor.
    pub fn run<L: EventListener>(
        &mut self,
        body: &[u8],
        term: &mut Term<L>,
        parser: &mut Processor,
        env: &Env,
    ) -> Outcome {
        let (command, payload) = parse(body);
        let mut out = Outcome::default();
        // The next chunk of a transmission: only its `m` (and `q`) keys.
        if let Some(loading) = &mut self.loading
            && command.keys.iter().all(|k| matches!(k, b'm' | b'q'))
        {
            loading.add(payload, command.more);
            if command.more {
                return out;
            }
            let loading = self.loading.take().expect("loading");
            let mut first = loading.command;
            if command.keys.contains(&b'q') {
                first.quiet = command.quiet;
            }
            let data = match loading.failed {
                Some(error) => Err(error),
                None => Ok(loading.data),
            };
            self.transmitted(first, data, term, parser, env, &mut out);
            return out;
        }
        // Whatever was arriving is abandoned for a new command.
        self.loading = None;
        match command.action {
            b't' | b'T' | b'q' => {
                let mut loading = Loading {
                    command,
                    data: Vec::new(),
                    pending: Vec::new(),
                    failed: None,
                };
                loading.add(payload, loading.command.more);
                if loading.command.more {
                    self.loading = Some(loading);
                    return out;
                }
                let data = match loading.failed {
                    Some(error) => Err(error),
                    None => Ok(loading.data),
                };
                self.transmitted(loading.command, data, term, parser, env, &mut out);
            }
            b'p' => {
                let id = match (command.id, command.number) {
                    (0, 0) => {
                        return out;
                    }
                    (0, number) => self.newest(number).unwrap_or(0),
                    (id, _) => id,
                };
                let result = self.place(id, &command, term, parser, env);
                out.reply = reply(&command, id, &result);
            }
            b'd' => {
                catch_up(term, parser);
                self.delete(&command, term, &mut out);
            }
            // Animation: not supported, and not answered.
            _ => {}
        }
        out
    }

    /// The newest image with `number`.
    fn newest(&self, number: u32) -> Option<u32> {
        self.images
            .iter()
            .filter(|(_, image)| image.number == number)
            .max_by_key(|(_, image)| image.used)
            .map(|(id, _)| *id)
    }

    /// A transmission is complete: decode it, keep it, and place it for `T`.
    fn transmitted<L: EventListener>(
        &mut self,
        command: Command,
        data: Result<Vec<u8>, String>,
        term: &mut Term<L>,
        parser: &mut Processor,
        env: &Env,
        out: &mut Outcome,
    ) {
        if command.id != 0 && command.number != 0 {
            out.reply = reply(
                &command,
                command.id,
                &Err("EINVAL:i and I both given".into()),
            );
            return;
        }
        let decoded = data
            .and_then(|data| read_medium(&command, data, &env.files))
            .and_then(|data| decode(&command, data));
        if command.action == b'q' {
            out.reply = reply(&command, command.id, &decoded.map(|_| ()));
            return;
        }
        let id = match command.id {
            0 => self.free_id(),
            id => id,
        };
        let (width, height, bgra) = match decoded {
            Ok(image) => image,
            Err(error) => {
                out.reply = reply(&command, id, &Err(error));
                return;
            }
        };
        // Sent again under its id: the old one and where it shows go.
        if let Some(old) = self.remove_image(id) {
            out.dropped.push(old);
        }
        self.used += 1;
        let Some(buffer) = image::RgbaImage::from_raw(width, height, bgra) else {
            out.reply = reply(&command, id, &Err("EINVAL:bad image data".into()));
            return;
        };
        self.images.insert(
            id,
            Image {
                number: command.number,
                width,
                height,
                render: Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(
                    buffer
                )])),
                used: self.used,
            },
        );
        self.keep_to_quota(id, out);
        let result = match command.action {
            b'T' => self.place(id, &command, term, parser, env),
            _ => Ok(()),
        };
        out.reply = reply(&command, id, &result);
    }

    /// An id no image has, for one sent with a number only.
    fn free_id(&mut self) -> u32 {
        loop {
            self.next_id = self.next_id.wrapping_add(1).max(1 << 24);
            if !self.images.contains_key(&self.next_id) {
                return self.next_id;
            }
        }
    }

    /// Let the least recently used images go while there is too much, all
    /// but `keep`.
    fn keep_to_quota(&mut self, keep: u32, out: &mut Outcome) {
        let mut total: usize = self
            .images
            .values()
            .map(|image| image.width as usize * image.height as usize * 4)
            .sum();
        while total > QUOTA {
            let Some(oldest) = self
                .images
                .iter()
                .filter(|(id, _)| **id != keep)
                .min_by_key(|(_, image)| image.used)
                .map(|(id, _)| *id)
            else {
                break;
            };
            let image = &self.images[&oldest];
            total -= image.width as usize * image.height as usize * 4;
            if let Some(render) = self.remove_image(oldest) {
                out.dropped.push(render);
            }
        }
    }

    /// Forget an image and its placements; its picture, to free.
    fn remove_image(&mut self, id: u32) -> Option<Arc<RenderImage>> {
        let image = self.images.remove(&id)?;
        self.placements.retain(|_, p| p.image != id);
        Some(image.render)
    }

    /// Show image `id` at the cursor.
    fn place<L: EventListener>(
        &mut self,
        id: u32,
        command: &Command,
        term: &mut Term<L>,
        parser: &mut Processor,
        env: &Env,
    ) -> Result<(), String> {
        self.used += 1;
        let used = self.used;
        let image = self
            .images
            .get_mut(&id)
            .ok_or_else(|| "ENOENT:no such image".to_string())?;
        image.used = used;
        let (x, y) = (command.x.min(image.width), command.y.min(image.height));
        let w = match command.w {
            0 => image.width - x,
            w => w.min(image.width - x),
        };
        let h = match command.h {
            0 => image.height - y,
            h => h.min(image.height - y),
        };
        if w == 0 || h == 0 {
            return Err("EINVAL:empty source rectangle".into());
        }
        let (cell_w, cell_h) = (env.cell.0.max(1.), env.cell.1.max(1.));
        let (cols, rows) = match (command.cols, command.rows) {
            (0, 0) => (
                ((w + command.cell_x) as f32 / cell_w).ceil() as u32,
                ((h + command.cell_y) as f32 / cell_h).ceil() as u32,
            ),
            (cols, 0) => (
                cols,
                (cols as f32 * cell_w * h as f32 / w as f32 / cell_h).ceil() as u32,
            ),
            (0, rows) => (
                (rows as f32 * cell_h * w as f32 / h as f32 / cell_w).ceil() as u32,
                rows,
            ),
            (cols, rows) => (cols, rows),
        };
        let (cols, rows) = (cols.clamp(1, MAX_CELLS), rows.clamp(1, MAX_CELLS));
        let whole = (x, y, w, h) == (0, 0, image.width, image.height);
        let render = if whole {
            image.render.clone()
        } else {
            crop(&image.render, image.width, x, y, w, h)
        };
        // A placement given an id replaces the one it had.
        if command.placement != 0 {
            self.placements
                .retain(|_, p| !(p.image == id && p.id == command.placement));
        }
        let key = self.next_placement;
        self.next_placement += 1;
        if command.unicode {
            // Nothing is drawn, nor does the cursor move. One without an id
            // takes the place of the last.
            self.placements
                .retain(|_, p| !(p.unicode && p.image == id && p.id == command.placement));
            self.placements.insert(
                key,
                Placement {
                    image: id,
                    id: command.placement,
                    cols,
                    rows,
                    offset: (0, 0),
                    z: command.z,
                    alt: false,
                    unicode: true,
                    render,
                },
            );
            return Ok(());
        }
        catch_up(term, parser);
        let alt = term
            .mode()
            .contains(alacritty_terminal::term::TermMode::ALT_SCREEN);
        self.placements.insert(
            key,
            Placement {
                image: id,
                id: command.placement,
                cols,
                rows,
                offset: (
                    command.cell_x.min(cell_w as u32),
                    command.cell_y.min(cell_h as u32),
                ),
                z: command.z,
                alt,
                unicode: false,
                render,
            },
        );

        // The cursor moves past the picture (unless told not to): down to
        // its last row, the screen scrolling for it, and right past it.
        let start = term.grid().cursor.point;
        let mut top = start.line.0;
        if !command.keep_cursor {
            for _ in 1..rows {
                parser.advance(term, b"\x1bD");
            }
            top = term.grid().cursor.point.line.0 - (rows as i32 - 1);
        }
        tag(term, key, top, start.column.0, cols, rows);
        if !command.keep_cursor {
            parser.advance(term, format!("\x1b[{cols}C").as_bytes());
        }
        self.collect(term);
        Ok(())
    }

    /// Past `PLACEMENTS`, let go of those of this screen whose cells are
    /// gone (written over, cleared, out of the history).
    fn collect<L: EventListener>(&mut self, term: &Term<L>) {
        if self.placements.len() <= self.collect_at.max(PLACEMENTS) {
            return;
        }
        let alt = term
            .mode()
            .contains(alacritty_terminal::term::TermMode::ALT_SCREEN);
        let grid = term.grid();
        let top = -(grid.history_size() as i32);
        let mut live = std::collections::HashSet::new();
        for line in top..grid.screen_lines() as i32 {
            let row = &grid[Line(line)];
            for col in 0..grid.columns() {
                if let Some((key, _, _)) = tag_of(&row[Column(col)]) {
                    live.insert(key);
                }
            }
        }
        self.placements
            .retain(|key, p| p.unicode || p.alt != alt || live.contains(key));
        self.collect_at = self.placements.len() * 2;
    }

    /// Where the placements on the screen start: their top left cell's line
    /// and column, by key.
    fn on_screen<L: EventListener>(&self, term: &Term<L>) -> HashMap<u64, (i32, i32)> {
        let grid = term.grid();
        let mut found = HashMap::new();
        for line in 0..grid.screen_lines() as i32 {
            let row = &grid[Line(line)];
            for col in 0..grid.columns() {
                if let Some((key, dx, dy)) = tag_of(&row[Column(col)])
                    && self.placements.contains_key(&key)
                {
                    found
                        .entry(key)
                        .or_insert((line - dy as i32, col as i32 - dx as i32));
                }
            }
        }
        found
    }

    /// `a=d`: the placements the command names go; with an upper case
    /// letter, the images left with none go too.
    fn delete<L: EventListener>(&mut self, command: &Command, term: &Term<L>, out: &mut Outcome) {
        let free = command.delete.is_ascii_uppercase();
        let what = command.delete.to_ascii_lowercase();
        let covers = |p: &Placement, (line, col): (i32, i32), x: Option<i32>, y: Option<i32>| {
            x.is_none_or(|x| (col..col + p.cols as i32).contains(&x))
                && y.is_none_or(|y| (line..line + p.rows as i32).contains(&y))
        };
        let gone: Vec<u64> = match what {
            b'i' | b'n' => {
                let id = match what {
                    b'n' => self.newest(command.number).unwrap_or(0),
                    _ => command.id,
                };
                self.placements
                    .iter()
                    .filter(|(_, p)| {
                        p.image == id && (command.placement == 0 || p.id == command.placement)
                    })
                    .map(|(key, _)| *key)
                    .collect()
            }
            b'r' => {
                let (from, to) = (command.x, command.y);
                self.placements
                    .iter()
                    .filter(|(_, p)| (from..=to).contains(&p.image))
                    .map(|(key, _)| *key)
                    .collect()
            }
            b'z' => self
                .placements
                .iter()
                .filter(|(_, p)| !p.unicode && p.z == command.z)
                .map(|(key, _)| *key)
                .collect(),
            b'a' | b'c' | b'p' | b'q' | b'x' | b'y' => {
                let cursor = term.grid().cursor.point;
                let (x, y) = match what {
                    b'c' => (Some(cursor.column.0 as i32), Some(cursor.line.0)),
                    b'p' | b'q' => (Some(command.x as i32 - 1), Some(command.y as i32 - 1)),
                    b'x' => (Some(command.x as i32 - 1), None),
                    b'y' => (None, Some(command.y as i32 - 1)),
                    _ => (None, None),
                };
                self.on_screen(term)
                    .into_iter()
                    .filter(|(key, at)| {
                        let p = &self.placements[key];
                        covers(p, *at, x, y) && (what != b'q' || p.z == command.z)
                    })
                    .map(|(key, _)| key)
                    .collect()
            }
            // Animation frames: none are kept.
            _ => Vec::new(),
        };
        let mut touched = Vec::new();
        for key in gone {
            if let Some(p) = self.placements.remove(&key) {
                touched.push(p.image);
            }
        }
        // `I` and `N` free the image even when it had no placement.
        if free && matches!(what, b'i' | b'n') {
            touched.push(match what {
                b'n' => self.newest(command.number).unwrap_or(0),
                _ => command.id,
            });
        }
        if free {
            for id in touched {
                if !self.placements.values().any(|p| p.image == id)
                    && let Some(render) = self.remove_image(id)
                {
                    out.dropped.push(render);
                }
            }
        }
    }
}

/// Apply the text a synchronized update holds back (`CSI ? 2026 h`, as Codex
/// draws its frames): what came before a command that goes by the cursor or
/// the screen. The rest of the frame is applied as it comes.
fn catch_up<L: EventListener>(term: &mut Term<L>, parser: &mut Processor) {
    if parser.sync_timeout().sync_timeout().is_some() {
        parser.stop_sync(term);
    }
}

impl Loading {
    /// Decode a chunk of the payload, a whole number of groups of four at a
    /// time (a chunk may end inside one; the last one need not be padded).
    fn add(&mut self, payload: &[u8], more: bool) {
        if self.failed.is_some() {
            return;
        }
        self.pending
            .extend(payload.iter().filter(|b| !b.is_ascii_whitespace()));
        let whole = if more {
            // Padding ends a chunk's own encoding: decoded as it is.
            if self.pending.last() == Some(&b'=') {
                self.pending.len()
            } else {
                self.pending.len() / 4 * 4
            }
        } else {
            self.pending.len()
        };
        let text: Vec<u8> = self.pending.drain(..whole).collect();
        if text.is_empty() {
            return;
        }
        match engine().decode(&text) {
            Ok(bytes) if self.data.len() + bytes.len() <= MAX_COMMAND => self.data.extend(bytes),
            Ok(_) => self.failed = Some("EFBIG:too much data".into()),
            Err(_) => self.failed = Some("EINVAL:bad base64".into()),
        }
    }
}

/// The answer to a command, unless it is to be quiet or names no image.
fn reply(command: &Command, id: u32, result: &Result<(), String>) -> Option<String> {
    let quiet = match result {
        Ok(()) => command.quiet >= 1,
        Err(_) => command.quiet >= 2,
    };
    if quiet || (command.id == 0 && command.number == 0) {
        return None;
    }
    let mut keys = format!("i={id}");
    if command.number != 0 {
        keys.push_str(&format!(",I={}", command.number));
    }
    if command.placement != 0 {
        keys.push_str(&format!(",p={}", command.placement));
    }
    let message = match result {
        Ok(()) => "OK",
        Err(error) => error.as_str(),
    };
    Some(format!("\x1b_G{keys};{message}\x1b\\"))
}

/// The image's bytes: the payload itself, or the file it names.
fn read_medium(command: &Command, data: Vec<u8>, files: &Files) -> Result<Vec<u8>, String> {
    if command.medium == b'd' {
        return Ok(data);
    }
    let name = String::from_utf8(data).map_err(|_| "EINVAL:bad file name".to_string())?;
    let path = match command.medium {
        b'f' | b't' => match files {
            Files::Local => PathBuf::from(&name),
            Files::Wsl(distro) => crate::backend::wsl::to_windows(distro.as_deref(), &name)
                .ok_or_else(|| "EBADF:not reachable".to_string())?,
            Files::None => return Err("EBADF:files on a server are not reachable".into()),
        },
        b's' if cfg!(target_os = "linux") && matches!(files, Files::Local) => {
            Path::new("/dev/shm").join(name.trim_start_matches('/'))
        }
        b's' => return Err("EBADF:shared memory is not supported".into()),
        _ => return Err("EINVAL:unknown transmission medium".into()),
    };
    let bytes = read_file(&path, command.offset, command.size);
    // A temporary file (and shared memory) is the terminal's to delete,
    // once read: only one that says it is one, where such files go.
    let temporary = command.medium == b't'
        && name.contains("tty-graphics-protocol")
        && [std::env::temp_dir(), "/tmp".into(), "/dev/shm".into()]
            .iter()
            .any(|dir| path.starts_with(dir));
    if temporary || command.medium == b's' {
        _ = std::fs::remove_file(&path);
    }
    bytes
}

fn read_file(path: &Path, offset: u64, size: u64) -> Result<Vec<u8>, String> {
    use std::io::{Seek as _, SeekFrom};
    let meta = std::fs::metadata(path).map_err(|e| format!("EBADF:{e}"))?;
    if !meta.is_file() {
        return Err("EBADF:not a regular file".into());
    }
    let mut file = std::fs::File::open(path).map_err(|e| format!("EBADF:{e}"))?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("EBADF:{e}"))?;
    }
    let limit = match size {
        0 => MAX_COMMAND as u64,
        size => size.min(MAX_COMMAND as u64),
    };
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("EBADF:{e}"))?;
    Ok(bytes)
}

/// The image's pixels as BGRA, with its size.
fn decode(command: &Command, data: Vec<u8>) -> Result<(u32, u32, Vec<u8>), String> {
    let data = if command.zlib {
        let mut out = Vec::new();
        flate2::read::ZlibDecoder::new(data.as_slice())
            .take(MAX_COMMAND as u64)
            .read_to_end(&mut out)
            .map_err(|_| "EINVAL:bad zlib data".to_string())?;
        out
    } else {
        data
    };
    let (width, height, mut pixels) = match command.format {
        100 => {
            let image = image::load_from_memory(&data)
                .map_err(|e| format!("EBADPNG:{e}"))?
                .into_rgba8();
            (image.width(), image.height(), image.into_raw())
        }
        24 | 32 => {
            let (width, height) = (command.width, command.height);
            let depth = (command.format / 8) as usize;
            let need = width as usize * height as usize * depth;
            if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
                return Err("EINVAL:bad image size".into());
            }
            if data.len() < need {
                return Err("ENODATA:too little image data".into());
            }
            let pixels = match depth {
                4 => data[..need].to_vec(),
                _ => data[..need]
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .flat_map(|&[r, g, b]| [r, g, b, 255])
                    .collect(),
            };
            (width, height, pixels)
        }
        _ => return Err("EINVAL:unknown format".into()),
    };
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return Err("EINVAL:bad image size".into());
    }
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok((width, height, pixels))
}

/// The part of a picture `width` wide at `x`, `y`, `w` by `h`.
fn crop(render: &RenderImage, width: u32, x: u32, y: u32, w: u32, h: u32) -> Arc<RenderImage> {
    let bytes = render.as_bytes(0).unwrap_or(&[]);
    let stride = width as usize * 4;
    let mut out = Vec::with_capacity(w as usize * h as usize * 4);
    for row in y..y + h {
        let start = row as usize * stride + x as usize * 4;
        out.extend_from_slice(bytes.get(start..start + w as usize * 4).unwrap_or(&[]));
    }
    out.resize(w as usize * h as usize * 4, 0);
    let buffer = image::RgbaImage::from_raw(w, h, out).expect("sized");
    Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(
        buffer
    )]))
}

/// Mark the cells placement `key` covers, from `top` (a screen line, which
/// may be above the screen after scrolling) and `left`: those on the screen.
fn tag<L: EventListener>(
    term: &mut Term<L>,
    key: u64,
    top: i32,
    left: usize,
    cols: u32,
    rows: u32,
) {
    let grid = term.grid_mut();
    let (lines, columns) = (grid.screen_lines() as i32, grid.columns());
    let history = grid.history_size() as i32;
    for dy in 0..rows as i32 {
        let line = top + dy;
        if line < -history {
            continue;
        }
        if line >= lines {
            break;
        }
        for dx in 0..cols as usize {
            let col = left + dx;
            if col >= columns {
                break;
            }
            let link = Hyperlink::new(Some("den-image"), format!("{TAG}{key}:{dx}:{dy}"));
            grid[Line(line)][Column(col)].set_hyperlink(Some(link));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Env, Files, Graphics, PLACEHOLDER, Piece, Placeholders, Shown, Splitter, mark, parse,
        tag_of, without_placeholders,
    };
    use alacritty_terminal::{
        Term,
        event::VoidListener,
        grid::Dimensions,
        index::{Column, Line},
        term::Config,
        vte::ansi::Processor,
    };
    use base64::Engine as _;

    struct Size(usize, usize);

    impl Dimensions for Size {
        fn total_lines(&self) -> usize {
            self.1
        }
        fn screen_lines(&self) -> usize {
            self.1
        }
        fn columns(&self) -> usize {
            self.0
        }
    }

    fn pieces(splitter: &mut Splitter, input: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        splitter.split(input, &mut |piece| {
            out.push(match piece {
                Piece::Text(t) => format!("text:{}", String::from_utf8_lossy(t)),
                Piece::Graphics(g) => format!("gfx:{}", String::from_utf8_lossy(g)),
                Piece::CellSize => "cell".into(),
                Piece::Version => "version".into(),
            })
        });
        out
    }

    #[test]
    fn commands_come_out_of_the_text() {
        let mut s = Splitter::default();
        assert_eq!(
            pieces(&mut s, b"ab\x1b_Ga=T;QUJD\x1b\\cd\x1b[16tef"),
            ["text:ab", "gfx:a=T;QUJD", "text:cd", "cell", "text:ef"]
        );
        // Other escapes pass through, other APCs too.
        assert_eq!(
            pieces(&mut s, b"\x1b[1mx\x1b_Xy\x1b\\"),
            ["text:\x1b[1mx\x1b_Xy\x1b\\"]
        );
    }

    #[test]
    fn commands_split_across_reads_come_out_whole() {
        let mut s = Splitter::default();
        assert_eq!(pieces(&mut s, b"ab\x1b"), ["text:ab"]);
        assert_eq!(pieces(&mut s, b"_Ga=t;QU"), Vec::<String>::new());
        assert_eq!(pieces(&mut s, b"JD\x1b"), Vec::<String>::new());
        assert_eq!(pieces(&mut s, b"\\z"), ["gfx:a=t;QUJD", "text:z"]);
        assert_eq!(pieces(&mut s, b"\x1b[1"), Vec::<String>::new());
        assert_eq!(pieces(&mut s, b"6t"), ["cell"]);
        assert_eq!(pieces(&mut s, b"a\x1b[>"), ["text:a"]);
        assert_eq!(pieces(&mut s, b"0q\x1b[>q"), ["version", "version"]);
        assert_eq!(pieces(&mut s, b"\x1b[>0c"), ["text:\x1b[>0c"]);
        // A carried escape that starts something else is text after all.
        assert_eq!(pieces(&mut s, b"\x1b"), Vec::<String>::new());
        assert_eq!(pieces(&mut s, b"[0m"), ["text:\x1b[0m"]);
    }

    #[test]
    fn keys_and_defaults() {
        let (c, payload) = parse(b"a=T,f=100,i=7,c=4,r=3,q=2,C=1,z=-5;QUJD");
        assert_eq!(
            (
                c.action,
                c.format,
                c.id,
                c.cols,
                c.rows,
                c.quiet,
                c.keep_cursor,
                c.z
            ),
            (b'T', 100, 7, 4, 3, 2, true, -5)
        );
        assert_eq!(payload, b"QUJD");
        let (c, _) = parse(b"m=1");
        assert_eq!(
            (c.action, c.format, c.medium, c.more),
            (b't', 32, b'd', true)
        );
    }

    fn rgba(w: u32, h: u32) -> String {
        base64::engine::general_purpose::STANDARD.encode(vec![200u8; (w * h * 4) as usize])
    }

    fn setup() -> (Term<VoidListener>, Processor, Graphics, Env) {
        let term = Term::new(Config::default(), &Size(20, 10), VoidListener);
        let env = Env {
            cell: (10., 20.),
            files: Files::None,
        };
        (term, Processor::new(), Graphics::default(), env)
    }

    fn tags(term: &Term<VoidListener>) -> Vec<(i32, usize, u32, u32)> {
        let grid = term.grid();
        let mut found = Vec::new();
        for line in -(grid.history_size() as i32)..grid.screen_lines() as i32 {
            for col in 0..grid.columns() {
                if let Some((_, dx, dy)) = tag_of(&grid[Line(line)][Column(col)]) {
                    found.push((line, col, dx, dy));
                }
            }
        }
        found
    }

    #[test]
    fn a_placement_covers_its_cells_and_moves_the_cursor() {
        let (mut term, mut parser, mut g, env) = setup();
        parser.advance(&mut term, b"\x1b[3;5H");
        // 30x40 pixels: 3 cells by 2 rows of 10x20.
        let body = format!("a=T,f=32,s=30,v=40,i=1;{}", rgba(30, 40));
        let out = g.run(body.as_bytes(), &mut term, &mut parser, &env);
        assert_eq!(out.reply.as_deref(), Some("\x1b_Gi=1;OK\x1b\\"));
        let found = tags(&term);
        assert_eq!(found.len(), 6);
        assert_eq!(found[0], (2, 4, 0, 0));
        assert_eq!(found[5], (3, 6, 2, 1));
        // Down to the last row, right past it.
        let cursor = term.grid().cursor.point;
        assert_eq!((cursor.line.0, cursor.column.0), (3, 7));
    }

    #[test]
    fn a_placement_in_a_synchronized_update_goes_where_the_cursor_was_moved() {
        let (mut term, mut parser, mut g, env) = setup();
        let mut splitter = Splitter::default();
        let body = format!("a=T,f=32,s=10,v=20,i=1,C=1,q=2;{}", rgba(10, 20));
        let frame = format!("\x1b[?2026h\x1b[4;6H\x1b_G{body}\x1b\\\x1b[1;1Hx\x1b[?2026l");
        splitter.split(frame.as_bytes(), &mut |piece| match piece {
            Piece::Text(text) => parser.advance(&mut term, text),
            Piece::Graphics(body) => {
                g.run(body, &mut term, &mut parser, &env);
            }
            Piece::CellSize | Piece::Version => {}
        });
        assert_eq!(tags(&term), [(3, 5, 0, 0)]);
        // The rest of the frame was applied too.
        assert_eq!(term.grid()[Line(0)][Column(0)].c, 'x');
    }

    #[test]
    fn a_placement_at_the_bottom_scrolls_the_screen_for_itself() {
        let (mut term, mut parser, mut g, env) = setup();
        parser.advance(&mut term, b"\x1b[10;1H");
        let body = format!("a=T,f=32,s=10,v=10,i=1,c=2,r=3,q=2;{}", rgba(10, 10));
        let out = g.run(body.as_bytes(), &mut term, &mut parser, &env);
        assert_eq!(out.reply, None);
        let found = tags(&term);
        assert_eq!(found.len(), 6);
        assert_eq!((found[0].0, found[5].0), (7, 9));
        // Scrolled off with the text, the cells keep it.
        parser.advance(&mut term, b"\r\n\r\n\r\n\r\n\r\n");
        assert_eq!(tags(&term)[0].0, 2);
    }

    #[test]
    fn keeping_the_cursor_and_chunks() {
        let (mut term, mut parser, mut g, env) = setup();
        let data = rgba(20, 20);
        let (first, rest) = data.split_at(8);
        let out = g.run(
            format!("a=T,f=32,s=20,v=20,i=3,C=1,m=1;{first}").as_bytes(),
            &mut term,
            &mut parser,
            &env,
        );
        assert!(out.reply.is_none());
        let out = g.run(
            format!("m=0;{rest}").as_bytes(),
            &mut term,
            &mut parser,
            &env,
        );
        assert_eq!(out.reply.as_deref(), Some("\x1b_Gi=3;OK\x1b\\"));
        assert_eq!(tags(&term).len(), 2);
        assert_eq!(term.grid().cursor.point.column.0, 0);
    }

    #[test]
    fn written_over_or_deleted_it_is_gone() {
        let (mut term, mut parser, mut g, env) = setup();
        let body = format!("a=T,f=32,s=10,v=20,i=1,C=1;{}", rgba(10, 20));
        g.run(body.as_bytes(), &mut term, &mut parser, &env);
        assert_eq!(tags(&term).len(), 1);
        parser.advance(&mut term, b"x");
        assert!(tags(&term).is_empty());

        g.run(b"a=p,i=1,C=1", &mut term, &mut parser, &env);
        let key = tag_of(&term.grid()[Line(0)][Column(1)]).unwrap().0;
        assert!(g.placement(key).is_some());
        let out = g.run(b"a=d,d=i,i=1", &mut term, &mut parser, &env);
        assert!(g.placement(key).is_none());
        assert!(out.dropped.is_empty());
        // Upper case: the image's data goes too.
        let out = g.run(b"a=d,d=I,i=1", &mut term, &mut parser, &env);
        assert_eq!(out.dropped.len(), 1);
        let out = g.run(b"a=p,i=1", &mut term, &mut parser, &env);
        assert_eq!(
            out.reply.as_deref(),
            Some("\x1b_Gi=1;ENOENT:no such image\x1b\\")
        );
    }

    #[test]
    fn placements_whose_cells_are_gone_are_let_go_of() {
        let (mut term, mut parser, mut g, env) = setup();
        let body = format!("a=t,f=32,s=10,v=20,i=1;{}", rgba(10, 20));
        g.run(body.as_bytes(), &mut term, &mut parser, &env);
        // Each drawn over the last, in the same cell.
        for _ in 0..=super::PLACEMENTS {
            g.run(b"a=p,i=1,C=1", &mut term, &mut parser, &env);
        }
        assert_eq!(g.placements.len(), 1);
        let key = tag_of(&term.grid()[Line(0)][Column(0)]).unwrap().0;
        assert!(g.placement(key).is_some());
    }

    #[test]
    fn queries_answer_without_keeping_anything() {
        let (mut term, mut parser, mut g, env) = setup();
        let out = g.run(
            b"a=q,i=31,s=1,v=1,f=24,t=d;AAAA",
            &mut term,
            &mut parser,
            &env,
        );
        assert_eq!(out.reply.as_deref(), Some("\x1b_Gi=31;OK\x1b\\"));
        let out = g.run(b"a=p,i=31", &mut term, &mut parser, &env);
        assert!(out.reply.unwrap().contains("ENOENT"));
        // Files on a server are out of reach.
        let out = g.run(b"a=q,i=32,t=f,f=100;L3RtcC94", &mut term, &mut parser, &env);
        assert!(out.reply.unwrap().contains("EBADF"));
    }

    #[test]
    fn png_with_a_size_in_columns_keeps_its_shape() {
        let (mut term, mut parser, mut g, env) = setup();
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(40, 20))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(png);
        // 4 columns of 10: 40 pixels wide, so 20 high, one row of 20.
        let body = format!("a=T,f=100,i=2,c=4;{data}");
        let out = g.run(body.as_bytes(), &mut term, &mut parser, &env);
        assert_eq!(out.reply.as_deref(), Some("\x1b_Gi=2;OK\x1b\\"));
        let found = tags(&term);
        assert_eq!(found.len(), 4);
        let key = tag_of(&term.grid()[Line(0)][Column(0)]).unwrap().0;
        assert_eq!(
            (
                g.placement(key).unwrap().cols,
                g.placement(key).unwrap().rows
            ),
            (4, 1)
        );
    }

    /// The pictures the placeholders on the screen show.
    fn shown(term: &Term<VoidListener>) -> Vec<Shown> {
        let grid = term.grid();
        let mut placeholders = Placeholders::default();
        for line in 0..grid.screen_lines() {
            for col in 0..grid.columns() {
                let cell = &grid[Line(line as i32)][Column(col)];
                if cell.c == PLACEHOLDER {
                    placeholders.push(line, col, cell);
                }
            }
        }
        placeholders.finish()
    }

    /// Rows `rows` of a picture `cols` wide, each cell marked with its row
    /// and column, at the screen row `top` and column 3.
    fn marked(top: usize, rows: std::ops::Range<usize>, cols: usize) -> String {
        const M: [char; 4] = ['\u{305}', '\u{30d}', '\u{30e}', '\u{310}'];
        rows.enumerate()
            .map(|(i, row)| {
                let cells: String = (0..cols)
                    .flat_map(|col| [PLACEHOLDER, M[row], M[col]])
                    .collect();
                format!("\x1b[{};4H{cells}", top + i + 1)
            })
            .collect()
    }

    #[test]
    fn marks_count_from_zero() {
        assert_eq!(mark('\u{305}'), Some(0));
        assert_eq!(mark('\u{30d}'), Some(1));
        assert_eq!(mark('\u{33d}'), Some(5));
        assert_eq!(mark('\u{1d244}'), Some(296));
        assert_eq!(mark('\u{301}'), None);
        assert_eq!(mark('a'), None);
    }

    #[test]
    fn placeholders_show_a_virtual_placement() {
        let (mut term, mut parser, mut g, env) = setup();
        // As Claude Code does: the id in the text's colour, 0x010203.
        let body = format!(
            "a=T,U=1,q=2,f=32,s=10,v=10,i=66051,c=4,r=3,p=1;{}",
            rgba(10, 10)
        );
        let out = g.run(body.as_bytes(), &mut term, &mut parser, &env);
        assert_eq!(out.reply, None);
        // Nothing is drawn by itself, and the cursor stays.
        assert!(tags(&term).is_empty());
        assert_eq!(term.grid().cursor.point.column.0, 0);

        let text = format!("\x1b[38;2;1;2;3m{}\x1b[39m", marked(2, 0..3, 4));
        parser.advance(&mut term, text.as_bytes());
        let whole = Shown {
            image: 66051,
            placement: 0,
            start: (2, 3),
            rows: 2..5,
            cols: 3..7,
        };
        assert_eq!(shown(&term), std::slice::from_ref(&whole));
        let p = g.virtual_placement(66051, 0).unwrap();
        assert_eq!((p.cols, p.rows), (4, 3));
        // 40 by 60 pixels of cells for a square: 40 by 40, in the middle.
        assert_eq!(p.fitted(env.cell), (0., 10., 40., 40.));
        assert!(g.virtual_placement(66051, 2).is_none());

        // Text over some of it covers that part only.
        parser.advance(&mut term, b"\x1b[4;5Hxx");
        let part = |rows, cols| Shown {
            rows,
            cols,
            ..whole.clone()
        };
        assert_eq!(
            shown(&term),
            [
                part(2..3, 3..7),
                part(3..4, 3..4),
                part(3..4, 6..7),
                part(4..5, 3..7),
            ]
        );
    }

    #[test]
    fn a_picture_scrolled_partly_out_starts_off_the_screen() {
        let (mut term, mut parser, ..) = setup();
        let text = format!("\x1b[38;5;42m{}", marked(0, 2..4, 2));
        parser.advance(&mut term, text.as_bytes());
        let found = shown(&term);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].image, found[0].start), (42, (-2, 3)));
        assert_eq!(found[0].rows, 0..2);
    }

    #[test]
    fn placeholders_go_on_from_the_one_to_their_left() {
        let (mut term, mut parser, ..) = setup();
        // The row in the first only, then nothing; the id's top byte too, and
        // the placement's id in the underline's colour.
        let text = "\x1b[38;5;42m\x1b[58;5;7m\u{10EEEE}\u{30d}\u{305}\u{30e}\u{10EEEE}\u{10EEEE}\
                    \x1b[38;5;43m\u{10EEEE}\u{305}\u{10EEEE}\u{305}";
        parser.advance(&mut term, text.as_bytes());
        let expected = |image, row: i32, cols: std::ops::Range<usize>| Shown {
            image,
            placement: 7,
            start: (-row, cols.start as i32),
            rows: 0..1,
            cols,
        };
        assert_eq!(
            shown(&term),
            [expected(42 + (2 << 24), 1, 0..3), expected(43, 0, 3..5)]
        );
    }

    #[test]
    fn virtual_placements_go_by_id_only() {
        let (mut term, mut parser, mut g, env) = setup();
        let body = format!("a=T,U=1,q=2,f=32,s=10,v=20,i=5;{}", rgba(10, 20));
        g.run(body.as_bytes(), &mut term, &mut parser, &env);
        // Sent again, it takes the place of the last.
        g.run(b"a=p,U=1,q=2,i=5,c=2,r=2", &mut term, &mut parser, &env);
        assert_eq!(g.placements.len(), 1);
        for all in ["a=d", "a=d,d=A", "a=d,d=z", "a=d,d=c"] {
            g.run(all.as_bytes(), &mut term, &mut parser, &env);
            assert!(g.virtual_placement(5, 0).is_some(), "{all}");
        }
        let out = g.run(b"a=d,d=I,i=5", &mut term, &mut parser, &env);
        assert!(g.virtual_placement(5, 0).is_none());
        assert_eq!(out.dropped.len(), 1);
    }

    #[test]
    fn a_virtual_placement_leaves_a_synchronized_update_whole() {
        let (mut term, mut parser, mut g, env) = setup();
        parser.advance(&mut term, b"\x1b[?2026hx");
        let body = format!("a=T,U=1,q=2,f=32,s=10,v=20,i=5;{}", rgba(10, 20));
        g.run(body.as_bytes(), &mut term, &mut parser, &env);
        assert_eq!(term.grid()[Line(0)][Column(0)].c, ' ');
        parser.advance(&mut term, b"\x1b[?2026l");
        assert_eq!(term.grid()[Line(0)][Column(0)].c, 'x');
    }

    #[test]
    fn copied_text_has_no_placeholders() {
        let text = "a\u{10EEEE}\u{305}\u{30d}\u{10EEEE}b e\u{305}\n│\u{10EEEE}\u{305}\n\nend ";
        assert_eq!(
            without_placeholders(text.into()),
            "a  b e\u{305}\n│\n\nend "
        );
    }
}
