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
//! Supported: transmission in one piece or in chunks, inline, from a file, a
//! temporary file or (on Linux) shared memory; PNG, RGB and RGBA, zlib
//! compressed or not; placement at the cursor with a source rectangle, a size
//! in cells, an offset in the first cell and a z-index; deletion by any of
//! the criteria; queries. Not supported: animation, Unicode placeholders
//! (`U=1`) and placements relative to others.

use std::{
    collections::HashMap,
    io::Read as _,
    path::{Path, PathBuf},
    sync::Arc,
};

use alacritty_terminal::{
    Term,
    event::EventListener,
    grid::Dimensions,
    index::{Column, Line},
    term::cell::{Cell, Hyperlink},
    vte::ansi::Processor,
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

/// A piece of output: text for the parser, or what den answers itself.
#[derive(Debug, PartialEq, Eq)]
pub enum Piece<'a> {
    Text(&'a [u8]),
    /// A graphics command's body: its keys, `;` and its payload.
    Graphics(&'a [u8]),
    /// `CSI 16 t`: the size of a cell in pixels.
    CellSize,
}

/// Takes graphics commands (and `CSI 16 t`, which the parser does not answer)
/// out of the output, across reads that split them.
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
const CELL_SIZE: &[u8] = b"\x1b[16t";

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
            } else if rest.starts_with(CELL_SIZE) {
                flush(each);
                each(Piece::CellSize);
                at = esc + CELL_SIZE.len();
                text = at;
            } else if APC.starts_with(rest) || CELL_SIZE.starts_with(rest) {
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
    /// The picture: the image, or the part of it the source names.
    pub render: Arc<RenderImage>,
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
        // Inside a synchronized update (`CSI ? 2026 h`), as Codex draws its
        // frames, the parser holds the text back until the update ends: what
        // came before the command (the cursor moved to where the picture goes)
        // is applied now, the rest of the frame as it comes.
        if parser.sync_timeout().sync_timeout().is_some() {
            parser.stop_sync(term);
        }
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
            b'd' => self.delete(&command, term, &mut out),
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
        if command.unicode {
            // Unicode placeholders: the image is kept, nothing is drawn.
            return Err("EINVAL:Unicode placeholders are not supported".into());
        }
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
            .retain(|key, p| p.alt != alt || live.contains(key));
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
                .filter(|(_, p)| p.z == command.z)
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
    use super::{Env, Files, Graphics, Piece, Splitter, parse, tag_of};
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
            Piece::CellSize => {}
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
}
