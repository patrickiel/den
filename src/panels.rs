//! The file and Settings pane kinds.
//!
//! `init` registers the builders that make a saved pane again from what its
//! `dump` saved: the file's here, the others' with their kinds.

use std::{
    collections::{BTreeSet, HashMap},
    path::{Component, Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, PoisonError},
};

use gpui_kit::assets::IconName;
use gpui_kit::base::{RangeHighlight, RenderedText, TextView, TextViewState, input::SearchMatcher};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{
        Editor, EditorState, Escape, Input, InputEvent, InputState, Position, Rope, RopeExt as _,
        Search, TabSize,
    },
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
    popover::Popover,
    switch::Switch,
    tab::TabBar,
    v_flex,
};
use gpui_kit::{prelude::FluentBuilder as _, *};
use serde_json::{Value, json};

use crate::{
    SaveFile,
    backend::ai::Engine,
    defaults::Kind,
    pane::{self, Pane, PaneEvent},
    settings::{Preset, Settings, SidebarSide, ThemeChoice},
};

pub const FILE: &str = "File";
pub const SETTINGS: &str = "Settings";
/// The key context of a Markdown preview, where Ctrl+F finds in it.
const PREVIEW: &str = "MarkdownPreview";

pub fn init(cx: &mut App) {
    crate::pdf::init(cx);
    cx.bind_keys([
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-f", Search, Some(PREVIEW)),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-f", Search, Some(PREVIEW)),
    ]);
    pane::register(cx, FILE, |data, window, cx| {
        let path = PathBuf::from(data["path"].as_str().unwrap_or_default());
        match data["untitled"].as_bool() {
            Some(true) => Rc::new(cx.new(|cx| FilePanel::untitled(path, window, cx))),
            _ => Rc::new(cx.new(|cx| FilePanel::new(path, window, cx))),
        }
    });
    pane::register(cx, SETTINGS, |_, window, cx| {
        Rc::new(cx.new(|cx| SettingsPanel::new(window, cx)))
    });
    pane::register(cx, crate::extension_panel::EXTENSION, |data, window, cx| {
        let id = data["id"].as_str().unwrap_or_default().to_string();
        let listing =
            serde_json::from_value::<crate::backend::extensions::Listing>(data["listing"].clone())
                .ok();
        // A preview whose extension got installed meanwhile opens as its page.
        let installed = crate::extensions::Extensions::get(cx).entry(&id).is_some();
        match listing.filter(|_| !installed) {
            Some(listing) => {
                Rc::new(cx.new(|cx| crate::extension_panel::ExtensionPanel::preview(listing, cx)))
            }
            None => {
                Rc::new(cx.new(|cx| crate::extension_panel::ExtensionPanel::new(id, window, cx)))
            }
        }
    });
    pane::register(cx, crate::extension_view::EXTENSION_VIEW, |data, _, cx| {
        Rc::new(cx.new(|cx| crate::extension_view::ExtensionView::restore(data, cx)))
    });
}

// ---------------------------------------------------------------------------
// File

/// What a file tab can show besides its text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    Text,
    Markdown,
    Svg,
    /// Its preview opens in the system's browser, as den draws no HTML.
    Html,
    /// A picture: shown as one, never as text.
    Image,
    /// Its pages, drawn by den (`pdf.rs`), never as text.
    Pdf,
    /// Played by den (`audio.rs`), never shown as text.
    Audio,
}

impl Look {
    /// Shown only, never read as text, edited or saved.
    fn binary(self) -> bool {
        matches!(self, Look::Image | Look::Pdf | Look::Audio)
    }

    fn of(path: &Path) -> Self {
        match path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
            .to_lowercase()
            .as_str()
        {
            "md" | "markdown" => Look::Markdown,
            "svg" => Look::Svg,
            "html" | "htm" | "xhtml" => Look::Html,
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "avif" => Look::Image,
            "pdf" => Look::Pdf,
            ext if crate::backend::audio::EXTENSIONS.contains(&ext) => Look::Audio,
            _ => Look::Text,
        }
    }
}

/// A picture, PDF or audio file: shown or played by its tab, never read as
/// text, so not compared as text either.
pub fn is_media(path: &Path) -> bool {
    Look::of(path).binary()
}

pub struct FilePanel {
    /// For an untitled tab, its name in the folder Save As starts in.
    path: PathBuf,
    /// A new file not saved yet (Ctrl+N): saving asks where to.
    untitled: bool,
    look: Look,
    /// Markdown and SVG: the preview shows instead of the source.
    preview: bool,
    /// A Markdown file's preview, kept to highlight what Find finds in it.
    markdown: Option<Entity<TextViewState>>,
    /// Find in the Markdown preview, once opened; its query stays after closing.
    find: Option<PreviewFind>,
    /// A PDF's pages.
    pdf: Option<Entity<crate::pdf::PdfView>>,
    /// An audio file's player.
    audio: Option<Entity<crate::audio::AudioView>>,
    /// The last SVG preview and the text it was made from.
    svg: Option<(SharedString, Arc<Image>)>,
    /// The pictures shown from files: an image's own, a Markdown preview's.
    pictures: Pictures,
    /// The encoding the file was read in and is saved in.
    encoding: String,
    /// Tabs or spaces, and the width: detected, or picked in the status bar.
    indent: (bool, usize),
    /// The buffer has Windows line endings (the status bar says which).
    crlf: bool,
    /// The highlighter's language.
    language: String,
    /// The file in the git index, for the gutter marks; `None` outside git.
    git_base: Option<String>,
    /// Lines that differ from `git_base`.
    marks: Vec<(usize, crate::dirty_diff::Mark)>,
    editor: Entity<EditorState>,
    /// The path over the tab, as VS Code's breadcrumbs.
    breadcrumbs: Entity<crate::breadcrumbs::Breadcrumbs>,
    /// The text as last read or saved; the tab is dirty while the buffer differs.
    saved: SharedString,
    dirty: bool,
    error: Option<SharedString>,
    /// The cursor's line (from 0) the extensions were last told of.
    cursor_line: Option<u32>,
    /// The file is on a server: read and saved off the UI thread.
    remote: bool,
    /// Not read yet (on its way from the server, or the server out of
    /// reach): the tab is empty and must not be saved over the file.
    unread: bool,
    /// Where the cursor goes once the file is read.
    pending_go_to: Option<(u32, u32, bool)>,
    _subscriptions: Vec<Subscription>,
}

/// Find in a Markdown preview, as the editor's without Replace: it searches
/// the text the preview shows, markup left out.
struct PreviewFind {
    open: bool,
    query: Entity<InputState>,
    match_case: bool,
    matcher: SearchMatcher,
    /// The preview's text the matches are in, to search again once it changes.
    searched: Option<RenderedText>,
    _subscription: Subscription,
}

impl FilePanel {
    pub fn new(path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let look = Look::of(&path);
        if crate::remote::is_remote(&path) {
            // Empty until the server has sent it.
            let (text, encoding) = (String::new(), "utf8".to_string());
            let mut this = Self::with_text(path, look, text, encoding, None, window, cx);
            this.unread = true;
            this.load(None, window, cx);
            return this;
        }
        let (text, encoding, error) = if look.binary() {
            (String::new(), "utf8".to_string(), gone(&path))
        } else {
            match crate::encoding::read(&path, None) {
                Ok((text, encoding)) => (text, encoding, None),
                Err(err) => (
                    String::new(),
                    "utf8".to_string(),
                    Some(SharedString::from(err)),
                ),
            }
        };
        Self::with_text(path, look, text, encoding, error, window, cx)
    }

    /// An empty tab named `path`'s file name, as VS Code's Untitled-1: on
    /// disk only once saved, where Save As puts it.
    pub fn untitled(path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::with_text(
            path,
            Look::Text,
            String::new(),
            "utf8".to_string(),
            None,
            window,
            cx,
        );
        this.untitled = true;
        this
    }

    fn with_text(
        path: PathBuf,
        look: Look,
        text: String,
        encoding: String,
        error: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let indent = crate::encoding::detect_indent(&text).unwrap_or((false, 4));
        let crlf = text.contains("\r\n");
        let state = crate::settings::AppState::get(cx);
        let preview = match look {
            Look::Markdown => state.preview_markdown,
            Look::Svg => state.preview_svg,
            _ => false,
        };
        let settings = Settings::get(cx).clone();
        let language = language_of(&path);
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(language.clone())
                .line_number(settings.line_numbers)
                .soft_wrap(settings.soft_wrap)
                .indent_guides(true)
                .context_menu(false)
                .tab_size(TabSize {
                    tab_size: indent.1,
                    hard_tabs: indent.0,
                })
                .default_value(text.clone())
        });

        let markdown =
            (look == Look::Markdown).then(|| cx.new(|cx| TextViewState::markdown(&text, cx)));
        let breadcrumbs = cx.new(|cx| crate::breadcrumbs::Breadcrumbs::new(Some(path.clone()), cx));

        let mut _subscriptions = vec![
            cx.subscribe(&editor, |this, editor, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = editor.read(cx).value();
                    this.crlf = text.contains("\r\n");
                    this.update_marks(&text, cx);
                    let dirty = text != this.saved;
                    if dirty != this.dirty {
                        this.dirty = dirty;
                        cx.emit(PaneEvent::Changed);
                        cx.notify();
                    }
                }
            }),
            cx.observe(&editor, |this, editor, cx| {
                // The extensions hear of the cursor when it is on another line.
                let line = editor.read(cx).cursor_position().line;
                if this.cursor_line != Some(line) && !this.untitled {
                    this.cursor_line = Some(line);
                    cx.emit(PaneEvent::Cursor {
                        path: this.path.clone(),
                        line: line + 1,
                    });
                }
                cx.notify()
            }),
            cx.observe_global_in::<Settings>(window, |this, window, cx| {
                let settings = Settings::get(cx).clone();
                this.editor.update(cx, |editor, cx| {
                    editor.set_line_number(settings.line_numbers, window, cx);
                    editor.set_soft_wrap(settings.soft_wrap, window, cx);
                });
                cx.notify();
            }),
            // An extension offering file views, or no longer.
            cx.observe_global::<crate::extensions::Extensions>(|_, cx| cx.notify()),
            cx.subscribe(&breadcrumbs, |_, _, event, cx| match event {
                crate::breadcrumbs::BreadcrumbsEvent::Open(path) => cx.emit(PaneEvent::OpenFile {
                    path: path.clone(),
                    line: None,
                    column: None,
                }),
            }),
        ];
        if let Some(markdown) = &markdown {
            // The preview's text changed under an open Find: search it again.
            _subscriptions.push(cx.observe(markdown, |this, markdown, cx| {
                let stale = this.find.as_ref().is_some_and(|find| {
                    find.open && find.searched.as_ref() != Some(&markdown.read(cx).rendered_text())
                });
                if stale {
                    this.search(false, cx);
                }
            }));
        }

        // Both read the file from this machine's disk.
        let remote = crate::remote::is_remote(&path);
        let pdf = (look == Look::Pdf && !remote)
            .then(|| cx.new(|cx| crate::pdf::PdfView::new(path.clone(), cx)));
        let audio = (look == Look::Audio && !remote)
            .then(|| cx.new(|cx| crate::audio::AudioView::new(path.clone(), cx)));

        cx.defer_in(window, |this, _, cx| this.refresh_git_base(cx));
        Self {
            path,
            untitled: false,
            look,
            preview,
            markdown,
            find: None,
            pdf,
            audio,
            svg: None,
            pictures: Pictures::default(),
            encoding,
            indent,
            crlf,
            language,
            git_base: None,
            marks: Vec::new(),
            editor,
            breadcrumbs,
            saved: text.into(),
            dirty: false,
            error,
            cursor_line: None,
            remote,
            unread: false,
            pending_go_to: None,
            _subscriptions,
        }
    }

    /// Read a file on a server (in `encoding`, or by what its bytes say),
    /// off the UI thread; the tab takes the text when it is here.
    fn load(&mut self, encoding: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.look.binary() {
            self.error = Some(
                "Pictures, PDFs and audio in a folder on a server cannot be shown yet.".into(),
            );
            return;
        }
        let task = crate::remote::spawn(&self.path, cx, {
            let path = self.path.clone();
            move || crate::encoding::read(&path, encoding.as_deref())
        });
        cx.spawn_in(window, async move |this, cx| {
            let read = task.await;
            _ = this.update_in(cx, |this, window, cx| this.loaded(read, window, cx));
        })
        .detach();
    }

    fn loaded(
        &mut self,
        read: Result<(String, String), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match read {
            Ok((text, encoding)) => {
                let first = std::mem::take(&mut self.unread);
                self.encoding = encoding;
                self.error = None;
                if first {
                    let (hard_tabs, size) =
                        crate::encoding::detect_indent(&text).unwrap_or((false, 4));
                    self.set_indent(hard_tabs, size, cx);
                }
                self.saved = text.clone().into();
                self.crlf = text.contains("\r\n");
                self.dirty = false;
                if let Some(markdown) = &self.markdown {
                    markdown.update(cx, |markdown, cx| markdown.set_text(&text, cx));
                }
                self.editor
                    .update(cx, |editor, cx| editor.set_value(text, window, cx));
                // Setting the value is no edit, so the marks are not told of it.
                let text = self.saved.clone();
                self.update_marks(&text, cx);
                self.refresh_git_base(cx);
                if let Some((line, column, focus)) = self.pending_go_to.take() {
                    self.go_to(line, column, focus, window, cx);
                }
                cx.emit(PaneEvent::Changed);
            }
            // Read before: the tab keeps what it has.
            Err(err) if !self.unread => {
                crate::toast::push(window, format!("Could not reopen: {err}"), cx)
            }
            Err(err) => self.error = Some(err.into()),
        }
        cx.notify();
    }

    /// The file on disk; none while untitled.
    pub fn path(&self) -> Option<&Path> {
        (!self.untitled).then_some(self.path.as_path())
    }

    /// The session root the breadcrumbs start under.
    pub fn set_root(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        self.breadcrumbs
            .update(cx, |breadcrumbs, cx| breadcrumbs.set_root(root, cx));
    }

    /// An untitled tab's name (`Untitled-1`).
    pub fn untitled_name(&self) -> Option<String> {
        self.untitled.then(|| {
            self.path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        })
    }

    /// Read the file from the git index again (after a save, a stage, a
    /// checkout), in the background, and mark the lines anew.
    pub fn refresh_git_base(&mut self, cx: &mut Context<Self>) {
        if self.look.binary() || self.untitled {
            return;
        }
        let task = crate::remote::spawn(&self.path, cx, {
            let path = self.path.clone();
            move || crate::dirty_diff::index_text(&path)
        });
        cx.spawn(async move |this, cx| {
            let base = task.await;
            _ = this.update(cx, |this, cx| {
                if this.git_base != base {
                    this.git_base = base;
                    let text = this.editor.read(cx).value();
                    this.update_marks(&text, cx);
                }
            });
        })
        .detach();
    }

    /// Mark the lines of `text` (the buffer) that differ from the index.
    fn update_marks(&mut self, text: &str, cx: &mut Context<Self>) {
        let marks = match &self.git_base {
            Some(base) => crate::dirty_diff::marks(base, text),
            None => Vec::new(),
        };
        if marks != self.marks {
            self.marks = marks;
            cx.notify();
        }
    }

    /// Put the cursor at `line` and `column` (both from 1), scrolled into view.
    pub fn go_to(
        &mut self,
        line: u32,
        column: u32,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.unread {
            self.pending_go_to = Some((line, column, focus));
            return;
        }
        let position = Position::new(line.saturating_sub(1), column.saturating_sub(1));
        self.editor.update(cx, |editor, cx| {
            editor.set_cursor_position(position, window, cx);
            if focus {
                editor.focus(window, cx);
            }
        });
    }

    /// Scroll so `line` (from 1) is the top row. A tab not laid out yet (just
    /// opened) gets it after its first frame. Not with soft wrap, where rows
    /// are not lines.
    pub fn scroll_to_top(&mut self, line: u32, window: &mut Window, cx: &mut Context<Self>) {
        self.scroll_to_top_or_retry(line, true, window, cx);
    }

    fn scroll_to_top_or_retry(
        &mut self,
        line: u32,
        retry: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if Settings::get(cx).soft_wrap {
            return;
        }
        let Some(line_height) = self.editor.read(cx).line_height() else {
            if retry {
                cx.on_next_frame(window, move |this, window, cx| {
                    this.scroll_to_top_or_retry(line, false, window, cx)
                });
            }
            return;
        };
        self.editor.update(cx, |editor, cx| {
            let x = editor.scroll_offset().x;
            let y = -line_height * line.saturating_sub(1) as f32;
            editor.set_scroll_offset(point(x, y), cx);
        });
    }

    /// Take what is on disk now (an agent edited the file, `git checkout`),
    /// keeping the cursor. A tab with unsaved changes keeps them.
    pub fn reload_from_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pdf) = &self.pdf {
            pdf.update(cx, |pdf, cx| pdf.reload(cx));
        }
        if let Some(audio) = &self.audio {
            audio.update(cx, |audio, cx| audio.reload(cx));
        }
        if self.look.binary() || self.untitled {
            if self.look.binary() && !self.remote {
                self.error = gone(&self.path);
            }
            return cx.notify();
        }
        if self.remote {
            // Never read (the server was out of reach): read it now.
            if self.unread {
                return self.load(None, window, cx);
            }
            self.refresh_git_base(cx);
            if self.dirty {
                return;
            }
            let task = crate::remote::spawn(&self.path, cx, {
                let (path, encoding) = (self.path.clone(), self.encoding.clone());
                move || crate::encoding::read(&path, Some(&encoding))
            });
            cx.spawn_in(window, async move |this, cx| {
                let Ok((text, _)) = task.await else { return };
                _ = this.update_in(cx, |this, window, cx| {
                    // Edited while it was on its way: the edits stay.
                    if !this.dirty {
                        this.take_from_disk(text, window, cx)
                    }
                });
            })
            .detach();
            return;
        }
        self.refresh_git_base(cx);
        if self.dirty {
            return;
        }
        let Ok((text, _)) = crate::encoding::read(&self.path, Some(&self.encoding)) else {
            return;
        };
        self.take_from_disk(text, window, cx);
    }

    /// Files changed on disk (`changed`: the files, and folders moved or
    /// removed whole): the pictures this tab shows from them are read again.
    pub fn pictures_changed(&mut self, changed: &BTreeSet<PathBuf>, cx: &mut Context<Self>) {
        if self.pictures.changed(changed, cx) {
            cx.notify();
        }
    }

    /// Show `text`, the file as it is on disk now, keeping the cursor.
    fn take_from_disk(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if text.as_str() == self.saved.as_ref() {
            return;
        }
        self.saved = text.clone().into();
        self.crlf = text.contains("\r\n");
        self.editor.update(cx, |editor, cx| {
            let position = editor.cursor_position();
            editor.set_value(text, window, cx);
            editor.set_cursor_position(position, window, cx);
        });
        // Setting the value is no edit, so the marks are not told of it.
        let text = self.saved.clone();
        self.update_marks(&text, cx);
        cx.notify();
    }

    fn save(&mut self, _: &SaveFile, window: &mut Window, cx: &mut Context<Self>) {
        if self.look.binary() {
            return;
        }
        // Where to first; formatted by what the name it gets says.
        if self.untitled {
            return self.save_as(window, cx);
        }
        // Format on save, when the file has a formatter; saved either way.
        // (Not a file on a server: its formatter is there, not here.)
        if Settings::get(cx).format_on_save && !self.remote {
            return self.format(true, window, cx);
        }
        self.write(window, cx);
    }

    /// Format Document: the buffer through the file's formatter, as one step
    /// to undo. With `then_save`, the file is saved after (also on failure).
    pub fn format(&mut self, then_save: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.remote {
            let message = "Format Document is not there for files on a server yet.";
            crate::toast::push(window, message, cx);
            if then_save {
                self.write(window, cx);
            }
            return;
        }
        let tool = match crate::backend::format::tool_for(&self.path) {
            Ok(tool) => tool,
            Err(err) => {
                if then_save {
                    self.write(window, cx);
                } else if let Some(kit) = crate::backend::format::kit_for(&self.path) {
                    self.offer_formatter(kit, window, cx);
                } else {
                    crate::toast::push(window, format!("Format: {err}"), cx);
                }
                return;
            }
        };
        let text = self.editor.read(cx).value().to_string();
        let path = self.path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let input = text.clone();
            let result = cx
                .background_spawn(async move { crate::backend::format::run(&tool, &path, &input) })
                .await;
            _ = this.update_in(cx, |this, window, cx| {
                match result {
                    // Edits made while it ran win over the result.
                    Ok(formatted)
                        if formatted != text
                            && this.editor.read(cx).value().as_ref() == text.as_str() =>
                    {
                        this.editor.update(cx, |editor, cx| {
                            let position = editor.cursor_position();
                            editor.replace_all(formatted, window, cx);
                            editor.set_cursor_position(position, window, cx);
                        });
                    }
                    Ok(_) => {}
                    Err(err) => crate::toast::push(window, format!("Format failed: {err}"), cx),
                }
                if then_save {
                    this.write(window, cx);
                }
            });
        })
        .detach();
    }

    /// Ask to download the missing formatter, then format with it.
    fn offer_formatter(
        &mut self,
        kit: &'static crate::backend::format::Kit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui_kit::component::WindowExt as _;
        let what = format!(
            "Format Document uses {name} for {}. Download {name} ({}) into den's data folder?",
            kit.formats,
            kit.download_size(),
            name = kit.name
        );
        let this = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let this = this.clone();
            dialog
                .title("Format Document")
                .description(what.clone())
                .ok_text("Download")
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    _ = this.update(cx, |this, cx| this.install_formatter(kit, window, cx));
                    true
                })
        });
    }

    fn install_formatter(
        &mut self,
        kit: &'static crate::backend::format::Kit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::toast::push(window, format!("Downloading {}…", kit.name), cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    crate::backend::format::install(
                        kit,
                        &crate::backend::http::Cancel::default(),
                        &mut |_, _, _| {},
                    )
                })
                .await;
            _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => this.format(false, window, cx),
                Err(err) => crate::toast::push(
                    window,
                    format!("Could not download {}: {err}", kit.name),
                    cx,
                ),
            });
        })
        .detach();
    }

    /// Ask where to save an untitled tab, then save it there as that file.
    fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.remote {
            return self.save_as_on_server(window, cx);
        }
        let dir = self
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let name = self.untitled_name().unwrap_or_default();
        let picked = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let Some(path) = picked.await.ok().and_then(Result::ok).flatten() else {
                return;
            };
            _ = this.update_in(cx, |this, window, cx| this.save_at(path, window, cx));
        })
        .detach();
    }

    /// The untitled tab becomes the file `path`, and is saved there.
    fn save_at(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        // Text it stays, whatever the name; a picture would not save.
        self.look = match Look::of(&path) {
            look if look.binary() => Look::Text,
            look => look,
        };
        self.set_language(&language_of(&path), cx);
        self.path = path;
        self.untitled = false;
        self.save(&SaveFile, window, cx);
    }

    /// Save As for a folder on a server: the system's dialog shows this
    /// machine's folders, so the path is typed, as the server writes it.
    fn save_as_on_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::component::WindowExt as _;
        let Some((host, _)) = crate::backend::remote::split(&self.path) else {
            return;
        };
        let dir = self
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let suggested = crate::remote::plain(&self.path);
        let input = cx.new(|cx| InputState::new(window, cx).default_value(suggested));
        let this = cx.weak_entity();
        window.open_alert_dialog(cx, {
            let input = input.clone();
            move |dialog, _, _| {
                let (input, this, dir) = (input.clone(), this.clone(), dir.clone());
                dialog
                    .title(format!("Save As, on {host}"))
                    .show_cancel(true)
                    .child(Input::new(&input))
                    .on_ok(move |_, window, cx| {
                        let text = input.read(cx).value().trim().to_string();
                        if text.is_empty() || text.ends_with('/') {
                            return false;
                        }
                        let path = crate::backend::remote::resolve(&dir, &text);
                        _ = this.update(cx, |this, cx| this.claim(path, window, cx));
                        true
                    })
            }
        });
        window.defer(cx, move |window, cx| {
            input.update(cx, |input, cx| input.focus(window, cx))
        });
    }

    /// Make the new file `path` on its server, then save the untitled tab
    /// there: a file that is there already is never written over.
    fn claim(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let task = crate::remote::spawn(&path, cx, {
            let path = path.clone();
            move || crate::backend::fs::create_file(&path)
        });
        cx.spawn_in(window, async move |this, cx| {
            let made = task.await;
            _ = this.update_in(cx, |this, window, cx| match made {
                Ok(()) if this.untitled => this.save_at(path, window, cx),
                Ok(()) => {}
                Err(err) => {
                    let name = crate::backend::remote::display(&path);
                    crate::toast::push(window, format!("Could not save as {name}: {err}"), cx)
                }
            });
        })
        .detach();
    }

    fn write(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.untitled {
            return self.save_as(window, cx);
        }
        let text = self.editor.read(cx).value();
        if self.remote {
            if self.unread {
                let message = "The file has not been read from the server: nothing to save.";
                return crate::toast::push(window, message, cx);
            }
            let task = crate::remote::spawn(&self.path, cx, {
                let (path, text, encoding) =
                    (self.path.clone(), text.clone(), self.encoding.clone());
                move || crate::encoding::write(&path, &text, &encoding)
            });
            cx.spawn_in(window, async move |this, cx| {
                let result = task.await;
                _ = this.update_in(cx, |this, window, cx| {
                    this.written(text, result, window, cx)
                });
            })
            .detach();
            return;
        }
        let result = crate::encoding::write(&self.path, &text, &self.encoding);
        self.written(text, result, window, cx);
    }

    /// `text` was saved, or could not be.
    fn written(
        &mut self,
        text: SharedString,
        result: Result<(), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(()) => {
                // Typed on while a server took the file: still unsaved.
                self.dirty = self.remote && self.editor.read(cx).value() != text;
                self.saved = text;
                self.error = None;
                self.refresh_git_base(cx);
                cx.emit(PaneEvent::Changed);
                cx.emit(PaneEvent::Saved(self.path.clone()));
            }
            Err(err) => {
                crate::toast::push(
                    window,
                    format!("Could not save {}: {err}", self.path.display()),
                    cx,
                );
            }
        }
        cx.notify();
    }
}

/// The language modes to pick from: highlighter id, name.
const LANGUAGES: &[(&str, &str)] = &[
    ("text", "Plain Text"),
    ("bash", "Shell"),
    ("css", "CSS"),
    ("html", "HTML"),
    ("javascript", "JavaScript"),
    ("json", "JSON"),
    ("markdown", "Markdown"),
    ("python", "Python"),
    ("rust", "Rust"),
    ("svelte", "Svelte"),
    ("toml", "TOML"),
    ("tsx", "TypeScript JSX"),
    ("typescript", "TypeScript"),
    ("yaml", "YAML"),
];

/// The extension doubles as the highlighter's language name; unknown ones
/// fall back to plain text inside the editor.
pub(crate) fn language_of(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match name.as_str() {
        "makefile" => return "make".into(),
        "cargo.lock" => return "toml".into(),
        _ => {}
    }
    match path.extension().and_then(|ext| ext.to_str()).unwrap_or("") {
        "mjs" | "cjs" | "jsx" => "javascript".into(),
        "mts" | "cts" => "typescript".into(),
        "htm" | "svg" | "xml" => "html".into(),
        ext => ext.to_lowercase(),
    }
}

impl EventEmitter<PaneEvent> for FilePanel {}

impl Focusable for FilePanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if let Some(pdf) = &self.pdf {
            return pdf.focus_handle(cx);
        }
        if let Some(audio) = &self.audio {
            return audio.focus_handle(cx);
        }
        match &self.markdown {
            Some(markdown) if self.preview => markdown.read(cx).focus_handle().clone(),
            _ => self.editor.focus_handle(cx),
        }
    }
}

impl Pane for FilePanel {
    fn kind(&self) -> &'static str {
        FILE
    }

    fn icon_element(&self, cx: &App) -> Option<AnyElement> {
        let name = self.path.file_name()?.to_string_lossy().to_string();
        Some(crate::file_icon::render(&name, 16., cx))
    }

    fn icon(&self, _: &App) -> IconName {
        match self.look {
            Look::Image | Look::Svg => IconName::Image,
            Look::Audio => IconName::Music,
            _ => IconName::FileCode,
        }
    }

    fn label(&self, _: &App) -> SharedString {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| self.path.display().to_string())
            .into()
    }

    fn is_dirty(&self, _: &App) -> bool {
        self.dirty
    }

    fn dump(&self, _: &App) -> Value {
        // An untitled tab comes back empty, as its unsaved edits are lost.
        match self.untitled {
            true => json!({ "path": self.path.to_string_lossy(), "untitled": true }),
            false => json!({ "path": self.path.to_string_lossy() }),
        }
    }
}

impl FilePanel {
    /// Switch Markdown or SVG between source and preview; the choice is
    /// remembered per type for the next file opened.
    fn set_preview(&mut self, preview: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.preview = preview;
        let look = self.look;
        crate::settings::AppState::update(cx, |state| match look {
            Look::Markdown => state.preview_markdown = preview,
            Look::Svg => state.preview_svg = preview,
            _ => {}
        });
        if !preview {
            self.editor
                .update(cx, |editor, cx| editor.focus(window, cx));
        } else if let Some(markdown) = &self.markdown {
            // So Ctrl+F finds in it.
            markdown.read(cx).focus_handle().clone().focus(window, cx);
        }
        cx.notify();
    }

    /// The file views the extensions offer for this file; none for a PDF or
    /// an audio file, which have no source to switch to.
    fn file_views(&self, cx: &App) -> Vec<(String, den_extension::FileView)> {
        match cx.try_global::<crate::extensions::Extensions>() {
            Some(extensions) if !self.untitled && self.pdf.is_none() && self.audio.is_none() => {
                extensions.file_views_for(&self.path)
            }
            _ => Vec::new(),
        }
    }

    /// Tell extension `id` its file view `view` was clicked; it opens what
    /// the view shows in the system's browser.
    fn open_view(&self, id: String, view: String, cx: &mut Context<Self>) {
        cx.emit(PaneEvent::FileView {
            id,
            view,
            path: self.path.clone(),
            line: self.editor.read(cx).cursor_position().line + 1,
        });
    }

    /// The Source / Preview switch of a Markdown or SVG file, Open in
    /// Browser of an HTML one, with the extensions' file views after, which
    /// open in the system's browser: at the right end of the bar over the
    /// tab.
    fn render_switch(
        &self,
        views: Vec<(String, den_extension::FileView)>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let previewable = matches!(self.look, Look::Markdown | Look::Svg);
        let html = self.look == Look::Html && !self.untitled;
        let preview = self.preview;
        let source = !self.preview;
        h_flex()
            .flex_none()
            .gap_1()
            .child(
                Button::new("source")
                    .xsmall()
                    .label("Source")
                    .map(|b| if source { b.primary() } else { b.ghost() })
                    .on_click(
                        cx.listener(|this, _, window, cx| this.set_preview(false, window, cx)),
                    ),
            )
            .when(previewable, |this| {
                this.child(
                    Button::new("preview")
                        .xsmall()
                        .label("Preview")
                        .map(|b| if preview { b.primary() } else { b.ghost() })
                        .on_click(
                            cx.listener(|this, _, window, cx| this.set_preview(true, window, cx)),
                        ),
                )
            })
            .when(html, |this| {
                this.child(
                    Button::new("open-in-browser")
                        .xsmall()
                        .ghost()
                        .label("Open in Browser")
                        .icon(Icon::new(IconName::SquareArrowOutUpRight))
                        .tooltip("Opens the file as saved")
                        .on_click(
                            cx.listener(|this, _, _, cx| crate::browser::open_file(&this.path, cx)),
                        ),
                )
            })
            .children(views.into_iter().enumerate().map(|(ix, (id, view))| {
                Button::new(("file-view", ix))
                    .xsmall()
                    .ghost()
                    .label(view.label)
                    .icon(Icon::new(IconName::SquareArrowOutUpRight))
                    .when(!view.tooltip.is_empty(), |b| b.tooltip(view.tooltip))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_view(id.clone(), view.id.clone(), cx)
                    }))
            }))
    }

    /// The preview of the buffer, unsaved edits included.
    fn render_preview(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let text = self.editor.read(cx).value();
        match (self.look, self.markdown.clone()) {
            (Look::Markdown, Some(markdown)) => {
                markdown.update(cx, |markdown, cx| markdown.set_text(&text, cx));
                // Images load relative to the document.
                let dir = self
                    .path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                v_flex()
                    .size_full()
                    .key_context(PREVIEW)
                    .on_action(
                        cx.listener(|this, _: &Search, window, cx| this.open_find(window, cx)),
                    )
                    .on_action(
                        cx.listener(|this, _: &Escape, window, cx| this.close_find(window, cx)),
                    )
                    .children(self.render_find(cx))
                    .child(
                        div().flex_1().min_h_0().px_6().py_4().child(
                            TextView::new(&markdown)
                                .scrollable(true)
                                .selectable(true)
                                .size_full()
                                .on_link_click({
                                    let editor = self.editor.downgrade();
                                    let markdown = markdown.downgrade();
                                    move |url, click, _, cx| {
                                        follow_link(url, click, &editor, &markdown, cx)
                                    }
                                })
                                .image_source({
                                    let pictures = self.pictures.clone();
                                    move |url| {
                                        let url = url.to_string();
                                        if url.contains("://") || url.starts_with("data:") {
                                            ImageSource::from(url)
                                        } else {
                                            pictures.source(&dir.join(url))
                                        }
                                    }
                                }),
                        ),
                    )
                    .into_any_element()
            }
            (Look::Svg, _) => {
                let image = match &self.svg {
                    Some((source, image)) if *source == text => image.clone(),
                    _ => {
                        let image = Arc::new(Image::from_bytes(
                            ImageFormat::Svg,
                            text.as_bytes().to_vec(),
                        ));
                        self.svg = Some((text, image.clone()));
                        image
                    }
                };
                picture(img(image), cx)
            }
            (Look::Pdf, _) => div()
                .size_full()
                .children(self.pdf.clone())
                .into_any_element(),
            (Look::Audio, _) => div()
                .size_full()
                .children(self.audio.clone())
                .into_any_element(),
            _ => picture(img(self.pictures.source(&self.path)), cx),
        }
    }

    /// Open Find over the Markdown preview, the preview's selection as its
    /// query when there is one; open already, select its query again.
    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(markdown) = &self.markdown else {
            return;
        };
        let selected = markdown.read(cx).selected_text();
        let find = self.find.get_or_insert_with(|| {
            let query = cx.new(|cx| InputState::new(window, cx).placeholder("Find"));
            let _subscription =
                cx.subscribe(&query, |this, _, event: &InputEvent, cx| match event {
                    InputEvent::Change => this.search(true, cx),
                    InputEvent::PressEnter { shift, .. } => this.step(!shift, cx),
                    _ => {}
                });
            PreviewFind {
                open: false,
                query,
                match_case: false,
                matcher: SearchMatcher::new(),
                searched: None,
                _subscription,
            }
        });
        find.open = true;
        find.query.update(cx, |query, cx| {
            let line = selected.lines().next().unwrap_or_default().trim();
            if !line.is_empty() {
                query.set_value(line.to_string(), window, cx);
            }
            query.focus(window, cx);
            query.select_all(window, cx);
        });
        // Setting the value is no change, so the search is not told of it.
        self.search(true, cx);
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(find) = self.find.as_mut().filter(|find| find.open) else {
            return cx.propagate();
        };
        find.open = false;
        self.highlight(false, cx);
        if let Some(markdown) = &self.markdown {
            markdown.read(cx).focus_handle().clone().focus(window, cx);
        }
    }

    /// Find the query in the preview's text, and highlight the matches.
    /// `reveal` (a new query) starts at the first match and scrolls to it;
    /// otherwise the current match stays where it can.
    fn search(&mut self, reveal: bool, cx: &mut Context<Self>) {
        let (Some(find), Some(markdown)) = (self.find.as_mut(), &self.markdown) else {
            return;
        };
        let text = markdown.read(cx).rendered_text();
        let current = find
            .matcher
            .current()
            .map(|ix| find.matcher.matched_ranges()[ix].start);
        find.matcher.update(&Rope::from(text.as_str()));
        find.matcher
            .update_query(&find.query.read(cx).value(), !find.match_case);
        if let Some(offset) = current.filter(|_| !reveal) {
            find.matcher.update_cursor_by_offset(offset);
        }
        find.searched = Some(text);
        self.highlight(reveal, cx);
    }

    /// Go to the next match, or the previous one.
    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(find) = self.find.as_mut() else {
            return;
        };
        if forward {
            find.matcher.next();
        } else {
            find.matcher.next_back();
        }
        self.highlight(true, cx);
    }

    /// Paint the matches of an open Find in the preview, the current one as
    /// the editor does, and scroll to that one when `reveal`.
    fn highlight(&mut self, reveal: bool, cx: &mut Context<Self>) {
        let (Some(find), Some(markdown)) = (&self.find, &self.markdown) else {
            return;
        };
        let ranges = find.matcher.matched_ranges();
        let current = find.matcher.current().filter(|_| find.open);
        let selection = cx.theme().selection;
        let others = Hsla {
            s: 0.1,
            ..selection
        };
        let highlights: Vec<_> = if find.open {
            ranges
                .iter()
                .map(|range| RangeHighlight::new(range.clone(), others))
                .chain(current.map(|ix| RangeHighlight::new(ranges[ix].clone(), selection)))
                .collect()
        } else {
            Vec::new()
        };
        markdown.update(cx, |markdown, cx| {
            _ = markdown.set_range_highlights(highlights, cx);
            if let Some(ix) = current.filter(|_| reveal) {
                _ = markdown.reveal_range(ranges[ix].clone(), cx);
            }
        });
        cx.notify();
    }

    /// The Find bar above the Markdown preview, as the editor's.
    fn render_find(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let find = self.find.as_ref().filter(|find| find.open)?;
        let found = !find.matcher.is_empty();
        let step = |id: &'static str, icon: IconName, tooltip: &'static str, forward: bool| {
            Button::new(id)
                .ghost()
                .xsmall()
                .icon(Icon::new(icon))
                .tooltip(crate::ui::key_label(tooltip))
                .disabled(!found)
                .on_click(cx.listener(move |this, _, _, cx| this.step(forward, cx)))
        };
        Some(
            h_flex()
                .flex_none()
                .px_3()
                .py_2()
                .gap_1()
                .bg(cx.theme().popover)
                .border_b_1()
                .border_color(cx.theme().border)
                .child(
                    div().flex_1().child(
                        Input::new(&find.query).small().suffix(
                            Button::new("find-case")
                                .xsmall()
                                .icon(Icon::new(IconName::CaseSensitive))
                                .tooltip("Match Case")
                                .map(|b| {
                                    if find.match_case {
                                        b.primary()
                                    } else {
                                        b.ghost()
                                    }
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(find) = this.find.as_mut() {
                                        find.match_case = !find.match_case;
                                    }
                                    this.search(true, cx);
                                })),
                        ),
                    ),
                )
                .child(step(
                    "find-prev",
                    IconName::ChevronLeft,
                    "Previous Match (Shift+Enter)",
                    false,
                ))
                .child(step(
                    "find-next",
                    IconName::ChevronRight,
                    "Next Match (Enter)",
                    true,
                ))
                .child(
                    div()
                        .min_w_16()
                        .text_sm()
                        .when(!found, |this| this.text_color(cx.theme().muted_foreground))
                        .child(find.matcher.label()),
                )
                .child(
                    Button::new("find-close")
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(IconName::Close))
                        .tooltip(crate::ui::key_label("Close (Escape)"))
                        .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
                )
                .into_any_element(),
        )
    }
}

impl FilePanel {
    /// Ask for `line` or `line:column` and go there.
    fn prompt_go_to_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::component::WindowExt as _;
        let lines = self.editor.read(cx).text().lines_len().max(1);
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(format!("Line (1–{lines}), or line:column"))
        });
        let this = cx.weak_entity();
        window.open_alert_dialog(cx, {
            let input = input.clone();
            move |dialog, _, _| {
                let input = input.clone();
                let this = this.clone();
                dialog
                    .title("Go to Line")
                    .show_cancel(true)
                    .child(Input::new(&input))
                    .on_ok(move |_, window, cx| {
                        let text = input.read(cx).value().to_string();
                        let mut parts = text.trim().split([':', ',']);
                        let Some(line) = parts.next().and_then(|l| l.trim().parse::<u32>().ok())
                        else {
                            return false;
                        };
                        let column = parts
                            .next()
                            .and_then(|c| c.trim().parse::<u32>().ok())
                            .unwrap_or(1);
                        _ = this.update(cx, |this, cx| this.go_to(line, column, true, window, cx));
                        true
                    })
            }
        });
        window.defer(cx, move |window, cx| {
            input.update(cx, |input, cx| input.focus(window, cx))
        });
    }

    fn set_indent(&mut self, hard_tabs: bool, size: usize, cx: &mut Context<Self>) {
        self.indent = (hard_tabs, size);
        self.editor.update(cx, |editor, cx| {
            editor.set_tab_size(
                TabSize {
                    tab_size: size,
                    hard_tabs,
                },
                cx,
            )
        });
        cx.notify();
    }

    fn set_language(&mut self, language: &str, cx: &mut Context<Self>) {
        self.language = language.to_string();
        self.editor.update(cx, |editor, cx| {
            editor.set_highlighter(language.to_string(), cx)
        });
        cx.notify();
    }

    /// Read the file again in `encoding` (unsaved changes would be lost:
    /// refused while there are any).
    fn reopen_with(&mut self, encoding: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.untitled {
            return;
        }
        if self.dirty {
            crate::toast::push(
                window,
                "Save or undo the changes before reopening the file in another encoding.",
                cx,
            );
            return;
        }
        if self.remote {
            return self.load(Some(encoding.to_string()), window, cx);
        }
        match crate::encoding::read(&self.path, Some(encoding)) {
            Ok((text, encoding)) => {
                self.encoding = encoding;
                self.saved = text.clone().into();
                self.crlf = text.contains("\r\n");
                self.editor
                    .update(cx, |editor, cx| editor.set_value(text, window, cx));
                let text = self.saved.clone();
                self.update_marks(&text, cx);
            }
            Err(err) => crate::toast::push(window, format!("Could not reopen: {err}"), cx),
        }
        cx.notify();
    }

    /// Save in `encoding` from now on.
    fn save_with(&mut self, encoding: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.untitled {
            self.encoding = encoding.to_string();
            return self.save_as(window, cx);
        }
        let previous = std::mem::replace(&mut self.encoding, encoding.to_string());
        let text = self.editor.read(cx).value();
        // On a server the one write comes below, off this thread; here only
        // whether the encoding can hold the text.
        let tried = match self.remote {
            true => crate::encoding::encode(&text, encoding).map(drop),
            false => crate::encoding::write(&self.path, &text, encoding),
        };
        if let Err(err) = tried {
            self.encoding = previous;
            crate::toast::push(
                window,
                format!(
                    "Could not save in {}: {err}",
                    crate::encoding::short_name(encoding)
                ),
                cx,
            );
            return cx.notify();
        }
        self.write(window, cx);
    }

    /// Change every line ending, as one step to undo.
    fn set_line_endings(&mut self, crlf: bool, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).value().to_string();
        let unix = text.replace("\r\n", "\n");
        let converted = if crlf {
            unix.replace('\n', "\r\n")
        } else {
            unix
        };
        if converted != text {
            self.editor.update(cx, |editor, cx| {
                let position = editor.cursor_position();
                editor.replace_all(converted, window, cx);
                editor.set_cursor_position(position, window, cx);
            });
        }
        self.crlf = crlf;
    }

    /// The bar under the file, as den's: cursor position (Go to Line),
    /// indentation, encoding (reopen or save in another), line endings and
    /// language mode, each a menu.
    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let editor = self.editor.read(cx);
        let position = editor.cursor_position();
        let crlf = self.crlf;
        let language = LANGUAGES
            .iter()
            .find(|(id, _)| *id == self.language)
            .map_or_else(
                || {
                    let mut chars = self.language.chars();
                    chars
                        .next()
                        .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
                        .unwrap_or_else(|| "Plain Text".into())
                },
                |(_, name)| name.to_string(),
            );
        let item = |id: &'static str, label: String| {
            Button::new(id)
                .ghost()
                .xsmall()
                .label(label)
                .text_color(theme.muted_foreground)
        };
        let (hard_tabs, size) = self.indent;
        let encoding = self.encoding.clone();
        let current_language = self.language.clone();
        let this = cx.weak_entity();
        h_flex()
            .flex_none()
            .h(px(22.))
            .px_2()
            .gap_1()
            .justify_end()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.status_bar)
            .text_xs()
            .child(
                item(
                    "status-position",
                    format!("Ln {}, Col {}", position.line + 1, position.character + 1),
                )
                .tooltip("Go to Line")
                .on_click(cx.listener(|this, _, window, cx| this.prompt_go_to_line(window, cx))),
            )
            .child({
                let this = this.clone();
                item(
                    "status-indent",
                    if hard_tabs {
                        format!("Tab Size: {size}")
                    } else {
                        format!("Spaces: {size}")
                    },
                )
                .tooltip("Indentation")
                .dropdown_menu_with_anchor(
                    Anchor::BottomRight,
                    move |menu, _, _| {
                        let mut menu = menu.label("INDENT USING SPACES");
                        for width in [2usize, 4, 8] {
                            let this = this.clone();
                            menu = menu.item(
                                PopupMenuItem::new(format!("{width} spaces"))
                                    .checked(!hard_tabs && size == width)
                                    .on_click(move |_, _, cx| {
                                        _ = this.update(cx, |this, cx| {
                                            this.set_indent(false, width, cx)
                                        });
                                    }),
                            );
                        }
                        let this = this.clone();
                        menu.separator().item(
                            PopupMenuItem::new("Indent Using Tabs")
                                .checked(hard_tabs)
                                .on_click(move |_, _, cx| {
                                    _ = this.update(cx, |this, cx| this.set_indent(true, 4, cx));
                                }),
                        )
                    },
                )
            })
            .child({
                let this = this.clone();
                item(
                    "status-encoding",
                    crate::encoding::short_name(&self.encoding).to_string(),
                )
                .tooltip("Encoding")
                .dropdown_menu_with_anchor(
                    Anchor::BottomRight,
                    move |menu, window, cx| {
                        let (reopen, save) = (this.clone(), this.clone());
                        let (reopen_current, save_current) = (encoding.clone(), encoding.clone());
                        menu.submenu("Reopen with Encoding", window, cx, move |menu, _, _| {
                            let mut menu = menu.max_h(px(420.)).scrollable(true);
                            for (id, name, _) in crate::encoding::ENCODINGS {
                                let this = reopen.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(*name)
                                        .checked(*id == reopen_current)
                                        .on_click(move |_, window, cx| {
                                            _ = this.update(cx, |this, cx| {
                                                this.reopen_with(id, window, cx)
                                            });
                                        }),
                                );
                            }
                            menu
                        })
                        .submenu(
                            "Save with Encoding",
                            window,
                            cx,
                            move |menu, _, _| {
                                let mut menu = menu.max_h(px(420.)).scrollable(true);
                                for (id, name, _) in crate::encoding::ENCODINGS {
                                    let this = save.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(*name)
                                            .checked(*id == save_current)
                                            .on_click(move |_, window, cx| {
                                                _ = this.update(cx, |this, cx| {
                                                    this.save_with(id, window, cx)
                                                });
                                            }),
                                    );
                                }
                                menu
                            },
                        )
                    },
                )
            })
            .child({
                let this = this.clone();
                item("status-eol", if crlf { "CRLF".into() } else { "LF".into() })
                    .tooltip("Line endings")
                    .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
                        let (lf, crlf_item) = (this.clone(), this.clone());
                        menu.item(PopupMenuItem::new("LF").checked(!crlf).on_click(
                            move |_, window, cx| {
                                _ = lf.update(cx, |this, cx| {
                                    this.set_line_endings(false, window, cx)
                                });
                            },
                        ))
                        .item(
                            PopupMenuItem::new("CRLF").checked(crlf).on_click(
                                move |_, window, cx| {
                                    _ = crlf_item.update(cx, |this, cx| {
                                        this.set_line_endings(true, window, cx)
                                    });
                                },
                            ),
                        )
                    })
            })
            .child(
                item("status-language", language)
                    .tooltip("Language mode")
                    .dropdown_menu_with_anchor(Anchor::BottomRight, move |menu, _, _| {
                        let mut menu = menu.label("LANGUAGE MODE").max_h(px(420.)).scrollable(true);
                        for (id, name) in LANGUAGES {
                            let this = this.clone();
                            menu = menu.item(
                                PopupMenuItem::new(*name)
                                    .checked(*id == current_language)
                                    .on_click(move |_, _, cx| {
                                        _ = this.update(cx, |this, cx| this.set_language(id, cx));
                                    }),
                            );
                        }
                        menu
                    }),
            )
    }
}

impl FilePanel {
    /// The gutter marks: a thin strip over the editor's left edge, painted
    /// at the rows the editor shows. Off with soft wrap, where rows are not
    /// lines.
    fn render_marks(&self, cx: &App) -> Option<AnyElement> {
        use crate::dirty_diff::Mark;
        if self.marks.is_empty() || Settings::get(cx).soft_wrap {
            return None;
        }
        let editor = self.editor.read(cx);
        let line_height = editor.line_height()?;
        let scroll = editor.scroll_offset().y;
        let theme = cx.theme();
        let colors = (theme.green, theme.blue, theme.red);
        let marks = self.marks.clone();
        Some(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    for (line, mark) in &marks {
                        let top = bounds.top() + scroll + line_height * *line as f32;
                        if top + line_height < bounds.top() || top > bounds.bottom() {
                            continue;
                        }
                        let (color, rect) = match mark {
                            Mark::Added => (
                                colors.0,
                                Bounds::new(point(bounds.left(), top), size(px(3.), line_height)),
                            ),
                            Mark::Modified => (
                                colors.1,
                                Bounds::new(point(bounds.left(), top), size(px(3.), line_height)),
                            ),
                            Mark::Deleted => (
                                colors.2,
                                Bounds::new(
                                    point(bounds.left(), top - px(2.)),
                                    size(px(6.), px(4.)),
                                ),
                            ),
                        };
                        window.paint_quad(fill(rect, color));
                    }
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .h_full()
            .w(px(6.))
            .into_any_element(),
        )
    }
}

impl FilePanel {
    /// The overview of the gutter marks beside the editor, as VS Code's
    /// ruler: where the changed lines are in the whole file. Press or drag
    /// to go there.
    fn render_overview(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::dirty_diff::Mark;
        if self.marks.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let colors = (theme.green, theme.blue, theme.red);
        let lines = self.editor.read(cx).text().lines_len().max(1);
        let marks = self.marks.clone();
        let bounds: std::rc::Rc<std::cell::Cell<Option<Bounds<Pixels>>>> = Default::default();
        let seek = {
            let bounds = bounds.clone();
            move |this: &mut Self, y: Pixels, window: &mut Window, cx: &mut Context<Self>| {
                let Some(area) = bounds.get() else { return };
                let t = ((y - area.top()) / area.size.height).clamp(0., 1.);
                let line = (t * lines as f32) as u32 + 1;
                this.go_to(line, 1, false, window, cx);
            }
        };
        let seek_move = seek.clone();
        Some(
            div()
                .id("file-overview")
                .flex_none()
                .w(px(8.))
                .h_full()
                .child(
                    canvas(
                        {
                            let bounds = bounds.clone();
                            move |area, _, _| bounds.set(Some(area))
                        },
                        move |area, _, window, _| {
                            let height = area.size.height;
                            let row = (height / lines as f32).max(px(2.));
                            for (line, mark) in &marks {
                                let y = area.top() + height * (*line as f32 / lines as f32);
                                let color = match mark {
                                    Mark::Added => colors.0,
                                    Mark::Modified => colors.1,
                                    Mark::Deleted => colors.2,
                                };
                                window.paint_quad(fill(
                                    Bounds::new(point(area.left() + px(2.), y), size(px(4.), row)),
                                    color,
                                ));
                            }
                        },
                    )
                    .size_full(),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        seek(this, event.position.y, window, cx)
                    }),
                )
                .on_mouse_move(
                    cx.listener(move |this, event: &MouseMoveEvent, window, cx| {
                        if event.pressed_button == Some(MouseButton::Left) {
                            seek_move(this, event.position.y, window, cx);
                        }
                    }),
                )
                .into_any_element(),
        )
    }
}

/// The editor's right-click menu, as den's: the edit actions (they go to the
/// editor and show their keys), Find and Replace, Go to Line and Format
/// Document.
fn editor_menu(menu: PopupMenu, focus: FocusHandle, this: WeakEntity<FilePanel>) -> PopupMenu {
    use gpui_kit::component::input::{Copy, Cut, Paste, Redo, Replace, Search, SelectAll, Undo};
    menu.action_context(focus)
        .menu("Cut", Box::new(Cut))
        .menu("Copy", Box::new(Copy))
        .menu("Paste", Box::new(Paste))
        .separator()
        .menu("Select All", Box::new(SelectAll))
        .menu("Undo", Box::new(Undo))
        .menu("Redo", Box::new(Redo))
        .separator()
        .menu("Find", Box::new(Search))
        .menu("Replace", Box::new(Replace))
        .item(
            PopupMenuItem::new("Go to Line…").on_click(move |_, window, cx| {
                _ = this.update(cx, |this, cx| this.prompt_go_to_line(window, cx));
            }),
        )
        .separator()
        .menu("Format Document", Box::new(crate::FormatDocument))
}

/// What the tab of a picture, PDF or audio file says once its file is gone.
fn gone(path: &Path) -> Option<SharedString> {
    (!path.is_file()).then(|| "The file is gone".into())
}

/// The pictures a tab shows from files on disk, each with what was last
/// drawn of it. gpui reads a path once and keeps the picture for good, so
/// that is dropped when a tab first shows the file and whenever the file
/// changes; the last picture stays on screen until the new one is decoded.
#[derive(Clone, Default)]
struct Pictures(Arc<Mutex<HashMap<PathBuf, Shown>>>);

#[derive(Default)]
struct Shown {
    /// Read from disk since this tab first showed it.
    fresh: bool,
    last: Option<Arc<RenderImage>>,
}

impl Pictures {
    /// The picture in the file at `path`, as it is on disk now.
    fn source(&self, path: &Path) -> ImageSource {
        // As the watcher names the file.
        let mut tidy = PathBuf::new();
        for part in path.components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => _ = tidy.pop(),
                part => tidy.push(part),
            }
        }
        let (pictures, path) = (self.0.clone(), tidy);
        pictures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(path.clone())
            .or_default();
        let resource = Resource::Path(path.as_path().into());
        ImageSource::Custom(Arc::new(move |window, cx| {
            let mut pictures = pictures.lock().unwrap_or_else(PoisonError::into_inner);
            let shown = pictures.entry(path.clone()).or_default();
            if !std::mem::replace(&mut shown.fresh, true) {
                cx.remove_asset::<ImgResourceLoader>(&resource);
            }
            let Some(read) = window.use_asset::<ImgResourceLoader>(&resource, cx) else {
                // Another tab showing this file may drop what is being read
                // here, and with it the word that it is read: look again.
                window.request_animation_frame();
                return shown.last.clone().map(Ok);
            };
            let now = read.as_ref().ok();
            if now.map(|image| image.id) != shown.last.as_ref().map(|image| image.id)
                && let Some(old) = std::mem::replace(&mut shown.last, now.cloned())
            {
                cx.drop_image(old, Some(window));
            }
            Some(read)
        }))
    }

    /// Have the pictures shown from the files in `changed`, or from under
    /// its folders, read again; whether there are any.
    fn changed(&self, changed: &BTreeSet<PathBuf>, cx: &mut App) -> bool {
        let mut any = false;
        let pictures = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for path in pictures.keys() {
            if path.ancestors().any(|at| changed.contains(at)) {
                cx.remove_asset::<ImgResourceLoader>(&Resource::Path(path.as_path().into()));
                any = true;
            }
        }
        any
    }
}

/// A link clicked in a Markdown preview: `#anchor` scrolls to the heading it
/// names, any other opens as the preview would open it.
fn follow_link(
    url: &SharedString,
    click: &ClickEvent,
    editor: &WeakEntity<EditorState>,
    markdown: &WeakEntity<TextViewState>,
    cx: &mut App,
) {
    if let Some(fragment) = url.strip_prefix('#') {
        let (Some(editor), Some(markdown)) = (editor.upgrade(), markdown.upgrade()) else {
            return;
        };
        let source = editor.read(cx).value();
        let rendered = markdown.read(cx).rendered_text();
        if let Some(offset) = heading_offset(&source, rendered.as_str(), fragment) {
            markdown.update(cx, |markdown, cx| {
                _ = markdown.reveal_range(offset..offset, cx)
            });
        }
        return;
    }
    let open = match click {
        ClickEvent::Mouse(click) => {
            matches!(click.up.button, MouseButton::Left | MouseButton::Middle)
        }
        ClickEvent::Keyboard(_) => true,
        ClickEvent::Touch(click) => !click.long_press,
    };
    if open {
        cx.open_url(url);
    }
}

/// Where in `rendered`, the text a Markdown preview of `source` shows, the
/// heading sits that `fragment` names, as GitHub names headings
/// (`## Two words` is `#two-words`, a second one `#two-words-1`).
fn heading_offset(source: &str, rendered: &str, fragment: &str) -> Option<usize> {
    let fragment = percent_decode(fragment).to_lowercase();
    let mut options = markdown::ParseOptions::gfm();
    // As the preview reads it: a front matter's closing `---` makes no heading.
    options.constructs.frontmatter = true;
    let root = markdown::to_mdast(source, &options).ok()?;
    let mut headings = Vec::new();
    collect_headings(&root, &mut headings);

    let mut slugs: HashMap<String, usize> = HashMap::new();
    let mut target = None;
    for (ix, text) in headings.iter().enumerate() {
        let base = slug(text);
        let seen = slugs.entry(base.clone()).or_default();
        let name = match *seen {
            0 => base,
            n => format!("{base}-{n}"),
        };
        *seen += 1;
        if name == fragment {
            target = Some(ix);
            break;
        }
    }
    // Failing a slug, the heading's own words.
    let target = target.or_else(|| {
        headings
            .iter()
            .position(|text| text.to_lowercase() == fragment)
    })?;
    let text = &headings[target];
    // A heading renders as a line of its own; table cells and list items
    // around it share theirs. Headings with the same words before it come
    // before it there too.
    let nth = headings[..target].iter().filter(|t| *t == text).count();
    let mut offset = 0;
    rendered
        .split_inclusive('\n')
        .filter_map(|line| {
            let start = offset;
            offset += line.len();
            (line.trim() == text).then_some(start)
        })
        .nth(nth)
}

/// The words of every heading under `node`, in order.
fn collect_headings(node: &markdown::mdast::Node, headings: &mut Vec<String>) {
    if let markdown::mdast::Node::Heading(_) = node {
        headings.push(node.to_string().trim().to_owned());
    } else if let Some(children) = node.children() {
        for child in children {
            collect_headings(child, headings);
        }
    }
}

/// A heading's anchor, as GitHub makes it: lower case, its spaces dashes,
/// punctuation other than `-` and `_` dropped.
fn slug(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            '-' | '_' => Some(c),
            c if c.is_alphanumeric() => Some(c),
            _ => None,
        })
        .collect()
}

/// `text` with its `%XX` escapes decoded, as a link's fragment may carry them.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut ix = 0;
    while ix < bytes.len() {
        let hex = bytes
            .get(ix + 1..ix + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[ix], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                ix += 3;
            }
            (byte, _) => {
                out.push(byte);
                ix += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A picture centred in the pane, at most its size.
fn picture(image: Img, cx: &App) -> AnyElement {
    div()
        .size_full()
        .p_4()
        .flex()
        .items_center()
        .justify_center()
        .bg(cx.theme().muted)
        .child(
            image
                .max_w_full()
                .max_h_full()
                .object_fit(ObjectFit::ScaleDown)
                .with_fallback(|| {
                    div()
                        .text_sm()
                        .child("Cannot show this image")
                        .into_any_element()
                }),
        )
        .into_any_element()
}

impl Render for FilePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let font_size = Settings::get(cx).editor_font_size;
        let previewable = matches!(self.look, Look::Markdown | Look::Svg);
        let views = self.file_views(cx);
        let html = self.look == Look::Html && !self.untitled;
        let switch = (previewable || html || !views.is_empty())
            .then(|| self.render_switch(views, cx).into_any_element());
        let crumbs = Settings::get(cx).breadcrumbs && !self.untitled;
        if crumbs {
            // Save As names an untitled tab's file.
            let path = self.path().map(Path::to_path_buf);
            self.breadcrumbs
                .update(cx, |breadcrumbs, cx| breadcrumbs.set_path(path, cx));
        }
        // The breadcrumbs, the switch at the right end.
        let bar = (crumbs || switch.is_some()).then(|| {
            h_flex()
                .flex_none()
                .w_full()
                .min_h(px(28.))
                .px_2()
                .py_0p5()
                .gap_2()
                .border_b_1()
                .border_color(cx.theme().border)
                .map(|this| match crumbs {
                    true => this.child(self.breadcrumbs.clone()),
                    false => this.child(div().flex_1()),
                })
                .children(switch)
        });
        let showing_preview = self.look.binary() || (previewable && self.preview);
        let preview = showing_preview.then(|| self.render_preview(cx));
        v_flex()
            .size_full()
            .on_action(cx.listener(Self::save))
            .when(!showing_preview, |this| {
                this.on_action(cx.listener(|this, _: &crate::GoToLine, window, cx| {
                    this.prompt_go_to_line(window, cx)
                }))
            })
            .children(bar)
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .px_3()
                        .py_1()
                        .text_sm()
                        .bg(cx.theme().danger)
                        .text_color(cx.theme().danger_foreground)
                        .child(error),
                )
            })
            .child(div().flex_1().min_h_0().map(|this| {
                match preview {
                    Some(preview) => this.child(preview),
                    None => this.child(
                        h_flex()
                            .size_full()
                            .child(
                                div()
                                    .id("editor-area")
                                    .relative()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .context_menu({
                                        let focus = self.editor.focus_handle(cx);
                                        let this = cx.weak_entity();
                                        move |menu, _, _| {
                                            editor_menu(menu, focus.clone(), this.clone())
                                        }
                                    })
                                    .child(
                                        Editor::new(&self.editor)
                                            .bordered(false)
                                            .p_0()
                                            .h(relative(1.))
                                            .font_family(crate::settings::mono_font(cx))
                                            .text_size(px(font_size)),
                                    )
                                    .when_some(self.render_marks(cx), |this, marks| {
                                        this.child(marks)
                                    }),
                            )
                            .when_some(self.render_overview(cx), |this, ruler| this.child(ruler)),
                    ),
                }
            }))
            .when(!self.look.binary() && !showing_preview, |this| {
                this.child(self.render_status(cx))
            })
    }
}

// ---------------------------------------------------------------------------
// Settings

pub struct SettingsPanel {
    focus_handle: FocusHandle,
    /// Filters the settings as you type, as den's search does.
    search: Entity<InputState>,
    /// Filters Keyboard Shortcuts the same way.
    shortcuts_search: Entity<InputState>,
    /// The Keyboard Shortcuts tab is showing rather than Settings.
    shortcuts: bool,
    font_family: Entity<InputState>,
    shell: Entity<InputState>,
    ai_command: Entity<InputState>,
    /// The imported colour themes.
    themes: Vec<crate::theme::Imported>,
    /// One name and one command field per preset, in the order of the list.
    preset_rows: Vec<(Entity<InputState>, Entity<InputState>, Vec<Subscription>)>,
    /// The Settings tab: the general settings, then the presets.
    scroll: ScrollHandle,
    /// The command whose new keys are being typed, if any.
    recording: Option<Recording>,
    _subscriptions: Vec<Subscription>,
}

/// New keys for a command, as they are typed: a key, or two for a chord.
struct Recording {
    id: String,
    strokes: Vec<String>,
    /// Takes every key before the keymap does, so den's own keys can be typed.
    _keys: Subscription,
}

impl SettingsPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = Settings::get(cx).clone();
        let font_family = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("The theme's monospace font")
                .default_value(settings.font_family.clone())
        });
        let shell = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(if cfg!(windows) {
                    "Automatic: pwsh, else Windows PowerShell"
                } else {
                    "Automatic: your login shell ($SHELL)"
                })
                .default_value(settings.shell.clone())
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search settings"));
        let shortcuts_search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search keyboard shortcuts"));
        // Filled in, to be edited rather than typed out.
        let ai_command = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::backend::ai::DEFAULT_COMMAND)
                .default_value(settings.ai_config().command)
        });
        let _subscriptions = vec![
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe(&shortcuts_search, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe(&ai_command, |_, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().trim().to_string();
                    Settings::update(cx, |s| s.ai_command = value);
                }
            }),
            cx.subscribe(&font_family, |_, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    Settings::update(cx, |s| s.font_family = value);
                }
            }),
            cx.subscribe(&shell, |_, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    Settings::update(cx, |s| s.shell = value);
                }
            }),
            // The dialog shows what it changes.
            cx.observe_global::<Settings>(|_, cx| cx.notify()),
        ];
        Self {
            focus_handle: cx.focus_handle(),
            search,
            shortcuts_search,
            shortcuts: false,
            font_family,
            shell,
            ai_command,
            themes: crate::theme::imported(),
            preset_rows: Vec::new(),
            scroll: ScrollHandle::new(),
            recording: None,
            _subscriptions,
        }
    }

    /// The search field of the tab showing.
    pub fn search_input(&self) -> Entity<InputState> {
        if self.shortcuts {
            self.shortcuts_search.clone()
        } else {
            self.search.clone()
        }
    }

    /// Show the presets (1) at the top of Settings, or Keyboard Shortcuts (2).
    pub fn show_section(&mut self, section: usize) {
        if section == 2 {
            self.shortcuts = true;
        } else {
            self.scroll.scroll_to_top_of_item(section);
        }
    }

    /// Switch to Keyboard Shortcuts or back to Settings, into its search field.
    fn show_shortcuts(&mut self, shortcuts: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.shortcuts == shortcuts {
            return;
        }
        self.shortcuts = shortcuts;
        self.recording = None;
        self.search_input()
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Start taking the keys for command `id`.
    fn record(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let keys = cx.intercept_keystrokes(move |event, _, cx| {
            cx.stop_propagation();
            _ = this.update(cx, |this, cx| this.recorded(&event.keystroke, cx));
        });
        self.recording = Some(Recording {
            id,
            strokes: Vec::new(),
            _keys: keys,
        });
        // Off the search field, so a typed letter goes nowhere.
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// A key while recording: Enter keeps the keys typed, Esc gives up, a
    /// modifier alone waits for its key, and a third key starts again.
    fn recorded(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) {
        let Some(recording) = &mut self.recording else {
            return;
        };
        let bare = keystroke.modifiers == Modifiers::none();
        match keystroke.key.as_str() {
            "shift" | "control" | "alt" | "platform" | "function" => return,
            "escape" if bare => self.recording = None,
            "enter" if bare && !recording.strokes.is_empty() => {
                let (id, keys) = (recording.id.clone(), recording.strokes.join(" "));
                self.recording = None;
                set_keys(&id, |list| *list = vec![keys], cx);
            }
            "enter" if bare => {}
            _ => {
                if recording.strokes.len() == 2 {
                    recording.strokes.clear();
                }
                recording.strokes.push(keystroke.unparse());
            }
        }
        cx.notify();
    }

    /// Ask for a VS Code theme file, import it and switch to it.
    /// Ask for a custom model's download link.
    fn add_model_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::component::WindowExt as _;
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("https://huggingface.co/…/model.gguf")
        });
        window.open_alert_dialog(cx, {
            let input = input.clone();
            move |dialog, _, _| {
                let input = input.clone();
                dialog
                    .title("Add Model from Link")
                    .description("A link to a .gguf file, such as a Hugging Face file page. It downloads on first use, or with its download button.")
                    .show_cancel(true)
                    .child(Input::new(&input))
                    .on_ok(move |_, window, cx| match crate::backend::ai::custom_model(&input.read(cx).value()) {
                        Ok(model) => {
                            add_custom_model(model, cx);
                            true
                        }
                        Err(err) => {
                            crate::toast::push(window, err, cx);
                            false
                        }
                    })
            }
        });
        window.defer(cx, move |window, cx| {
            input.update(cx, |input, cx| input.focus(window, cx))
        });
    }

    /// Pick a custom model's .gguf file.
    fn add_model_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Add Model".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            _ = this.update_in(cx, |_, window, cx| {
                match crate::backend::ai::custom_model(&path.to_string_lossy()) {
                    Ok(model) => add_custom_model(model, cx),
                    Err(err) => crate::toast::push(window, err, cx),
                }
            });
        })
        .detach();
    }

    fn import_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import Theme".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            _ = this.update_in(cx, |this, window, cx| match crate::theme::import(&path) {
                Ok(id) => {
                    this.themes = crate::theme::imported();
                    let dark = this
                        .themes
                        .iter()
                        .find(|t| t.id == id)
                        .is_none_or(|t| t.theme.dark);
                    Settings::update(cx, |s| {
                        s.color_theme = id;
                        s.theme = if dark {
                            ThemeChoice::Dark
                        } else {
                            ThemeChoice::Light
                        };
                    });
                }
                Err(err) => {
                    crate::toast::push(
                        window,
                        format!("Could not import {}: {err:#}", path.display()),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// Keep one pair of fields per preset; rebuilt when the list changes
    /// shape (a preset added, removed or moved).
    fn sync_preset_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let presets = Settings::get(cx).presets.clone();
        let same = presets.len() == self.preset_rows.len()
            && presets
                .iter()
                .zip(&self.preset_rows)
                .all(|(preset, (name, command, _))| {
                    name.read(cx).value() == preset.name.as_str()
                        && command.read(cx).value() == preset.command.as_str()
                });
        if same {
            return;
        }
        self.preset_rows = presets
            .iter()
            .enumerate()
            .map(|(ix, preset)| {
                let name = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("Name")
                        .default_value(preset.name.clone())
                });
                let command = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("Command")
                        .default_value(preset.command.clone())
                });
                let subscriptions = vec![
                    cx.subscribe(&name, move |_, input, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            let value = input.read(cx).value().to_string();
                            Settings::update(cx, |s| {
                                if let Some(preset) = s.presets.get_mut(ix) {
                                    preset.name = value;
                                }
                            });
                        }
                    }),
                    cx.subscribe(&command, move |_, input, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            let value = input.read(cx).value().to_string();
                            Settings::update(cx, |s| {
                                if let Some(preset) = s.presets.get_mut(ix) {
                                    preset.command = value;
                                }
                            });
                        }
                    }),
                ];
                (name, command, subscriptions)
            })
            .collect();
    }

    /// The presets of one section (agents, terminals or `links`), as den
    /// lists them: mark (click for another colour), pin, name, command,
    /// order, remove.
    fn render_presets(&self, kind: Kind, links: bool, cx: &mut Context<Self>) -> Div {
        let agents = kind == Kind::Agents;
        let theme = cx.theme().clone();
        let presets = Settings::get(cx).presets.clone();
        let indices: Vec<usize> = presets
            .iter()
            .enumerate()
            .filter(|(_, p)| p.kind() == kind && p.browser == links)
            .map(|(ix, _)| ix)
            .collect();
        let defaults: Vec<Preset> = crate::settings::default_presets()
            .into_iter()
            .filter(|p| p.kind() == kind && p.browser == links)
            .collect();
        let is_default = indices.iter().map(|&ix| &presets[ix]).eq(defaults.iter());
        let section = match kind {
            _ if links => "link",
            Kind::Agents => "agent",
            _ => "terminal",
        };
        v_flex()
            .w_full()
            .rounded(px(6.))
            .border_1()
            .border_color(theme.border)
            .children(indices.iter().enumerate().filter_map(|(pos, &ix)| {
                let preset = presets.get(ix)?;
                let (name, command, _) = self.preset_rows.get(ix)?;
                let previous = pos.checked_sub(1).map(|p| indices[p]);
                let next = indices.get(pos + 1).copied();
                let pinned = preset.pinned;
                Some(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            Popover::new(SharedString::from(format!("preset-picker-{ix}")))
                                .anchor(Anchor::TopLeft)
                                .trigger(
                                    Button::new(SharedString::from(format!("preset-mark-{ix}")))
                                        .ghost()
                                        .small()
                                        .child(crate::layout_view::preset_badge(preset, cx))
                                        .tooltip("Icon and colour"),
                                )
                                .content(move |_, _, cx| crate::preset_icon::picker(ix, cx)),
                        )
                        .child(
                            Button::new(SharedString::from(format!("preset-pin-{ix}")))
                                .small()
                                .icon(Icon::new(if pinned {
                                    IconName::Pin
                                } else {
                                    IconName::PinOff
                                }))
                                .map(|b| if pinned { b.primary() } else { b.ghost() })
                                .tooltip(if pinned {
                                    "Pinned: a button on every tab strip"
                                } else {
                                    "Pin to the tab strips"
                                })
                                .on_click(move |_, _, cx| {
                                    Settings::update(cx, |s| {
                                        if let Some(preset) = s.presets.get_mut(ix) {
                                            preset.pinned = !preset.pinned;
                                        }
                                    })
                                }),
                        )
                        .child(
                            div()
                                .w(px(180.))
                                .flex_none()
                                .child(Input::new(name).small()),
                        )
                        .child(div().flex_1().min_w_0().child(Input::new(command).small()))
                        .child(
                            Button::new(SharedString::from(format!("preset-up-{ix}")))
                                .ghost()
                                .small()
                                .icon(Icon::new(IconName::ArrowUp))
                                .disabled(previous.is_none())
                                .tooltip("Earlier")
                                .on_click(move |_, _, cx| {
                                    if let Some(previous) = previous {
                                        Settings::update(cx, |s| s.presets.swap(ix, previous));
                                    }
                                }),
                        )
                        .child(
                            Button::new(SharedString::from(format!("preset-down-{ix}")))
                                .ghost()
                                .small()
                                .icon(Icon::new(IconName::ArrowDown))
                                .disabled(next.is_none())
                                .tooltip("Later")
                                .on_click(move |_, _, cx| {
                                    if let Some(next) = next {
                                        Settings::update(cx, |s| s.presets.swap(ix, next));
                                    }
                                }),
                        )
                        .child(
                            Button::new(SharedString::from(format!("preset-remove-{ix}")))
                                .ghost()
                                .small()
                                .icon(Icon::new(IconName::X))
                                .tooltip("Remove")
                                .on_click(move |_, _, cx| {
                                    Settings::update(cx, |s| {
                                        if ix < s.presets.len() {
                                            s.presets.remove(ix);
                                        }
                                    })
                                }),
                        ),
                )
            }))
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .child(
                        Button::new(SharedString::from(format!("preset-add-{section}")))
                            .small()
                            .outline()
                            .icon(Icon::new(IconName::Plus))
                            .label("Add Preset")
                            .on_click(move |_, _, cx| {
                                Settings::update(cx, |s| {
                                    let name = if agents {
                                        "New agent"
                                    } else if links {
                                        "New page"
                                    } else {
                                        "New preset"
                                    };
                                    s.presets.push(Preset {
                                        agent: agents,
                                        browser: links,
                                        ..Preset::new(name, "")
                                    })
                                })
                            }),
                    )
                    .child(
                        Button::new(SharedString::from(format!("preset-reset-{section}")))
                            .small()
                            .ghost()
                            .label("Reset to Defaults")
                            .disabled(is_default)
                            .on_click(move |_, window, cx| {
                                confirm_reset_presets(kind, section, window, cx)
                            }),
                    ),
            )
    }
}

impl SettingsPanel {
    /// The theme menu: the built-in and imported themes (hovering one
    /// previews it), Import and Remove.
    fn render_theme_menu(
        &self,
        settings: &Settings,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let builtin = settings.color_theme.is_empty();
        let imported: Vec<(String, String, bool)> = self
            .themes
            .iter()
            .map(|t| (t.id.clone(), t.theme.name.clone(), t.theme.dark))
            .collect();
        let current_theme = if builtin {
            if settings.theme == ThemeChoice::Dark {
                "Dark".to_string()
            } else {
                "Light".to_string()
            }
        } else {
            imported
                .iter()
                .find(|(id, ..)| *id == settings.color_theme)
                .map_or_else(|| settings.color_theme.clone(), |(_, name, _)| name.clone())
        };
        let (base, color_theme) = (settings.theme, settings.color_theme.clone());
        let this = cx.weak_entity();
        Button::new("theme")
            .small()
            .outline()
            .label(current_theme)
            .icon(Icon::new(IconName::ChevronDown))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
                // Hovering a theme previews it; closing the menu goes back to the chosen one.
                cx.subscribe_self(|_, _: &DismissEvent, cx| crate::theme::apply(cx))
                    .detach();
                let item = |label: String, choice: ThemeChoice, id: String, checked: bool| {
                    let hover_id = id.clone();
                    PopupMenuItem::element(move |_, _| {
                        let id = hover_id.clone();
                        div()
                            .id(SharedString::from(format!("theme-item-{label}")))
                            .w_full()
                            .child(label.clone())
                            .on_hover(move |hovered, _, cx| {
                                if *hovered {
                                    crate::theme::preview(choice, &id, cx);
                                }
                            })
                    })
                    .checked(checked)
                    .on_click(move |_, _, cx| {
                        let id = id.clone();
                        Settings::update(cx, |s| {
                            s.theme = choice;
                            s.color_theme = id;
                        })
                    })
                };
                let mut menu = menu
                    .item(item(
                        "Dark".into(),
                        ThemeChoice::Dark,
                        String::new(),
                        builtin && base == ThemeChoice::Dark,
                    ))
                    .item(item(
                        "Light".into(),
                        ThemeChoice::Light,
                        String::new(),
                        builtin && base == ThemeChoice::Light,
                    ));
                if !imported.is_empty() {
                    menu = menu.separator();
                }
                for (id, name, dark) in &imported {
                    let choice = if *dark {
                        ThemeChoice::Dark
                    } else {
                        ThemeChoice::Light
                    };
                    menu = menu.item(item(name.clone(), choice, id.clone(), color_theme == *id));
                }
                let import = this.clone();
                menu = menu.separator().item(
                    PopupMenuItem::new("Import VS Code Theme…")
                        .icon(Icon::new(IconName::FolderOpen))
                        .on_click(move |_, window, cx| {
                            _ = import.update(cx, |this, cx| this.import_theme(window, cx));
                        }),
                );
                if !builtin {
                    let remove = this.clone();
                    menu = menu.item(
                        PopupMenuItem::new("Remove This Theme")
                            .icon(Icon::new(IconName::Trash))
                            .on_click(move |_, _, cx| {
                                _ = remove.update(cx, |this, cx| {
                                    let id = Settings::get(cx).color_theme.clone();
                                    crate::theme::remove(&id);
                                    this.themes = crate::theme::imported();
                                    Settings::update(cx, |s| s.color_theme.clear());
                                });
                            }),
                    );
                }
                menu
            })
    }

    /// The AI model menu: den's presets and the added models, each with
    /// its download, and adding one by link or file.
    fn render_ai_model(
        &self,
        settings: &Settings,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        use crate::backend::ai;
        let current = settings.ai_model.clone();
        let label = ai::MODEL_PRESETS
            .iter()
            .find(|p| p.url == current)
            .map_or_else(|| ai::model_name(&current), |p| p.name.to_string());
        // The added models, and the chosen one when it is neither a preset nor on the list.
        let mut customs = settings.ai_custom_models.clone();
        if !ai::MODEL_PRESETS.iter().any(|p| p.url == current) && !customs.contains(&current) {
            customs.push(current.clone());
        }
        let this = cx.weak_entity();
        Button::new("ai-model")
            .small()
            .outline()
            .label(label)
            .icon(Icon::new(IconName::ChevronDown))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                for preset in ai::MODEL_PRESETS {
                    let (url, name, context) = (preset.url, preset.name, preset.context);
                    let detail = format!("{} · {}", preset.size, preset.fits);
                    menu = menu.item(
                        PopupMenuItem::element(move |_, cx| {
                            menu_entry(
                                format!("ai-model-{name}"),
                                name,
                                &detail,
                                vec![model_download(url)],
                                cx,
                            )
                        })
                        .checked(current == url)
                        .on_click(move |_, _, cx| {
                            Settings::update(cx, |s| {
                                s.ai_model = url.to_string();
                                s.ai_context_size = context;
                            })
                        }),
                    );
                }
                if !customs.is_empty() {
                    menu = menu.separator();
                }
                for model in &customs {
                    let (model, pick) = (model.clone(), model.clone());
                    let checked = current == model;
                    menu = menu.item(
                        PopupMenuItem::element(move |_, cx| {
                            let detail = if ai::is_download(&model) {
                                "link"
                            } else {
                                "file"
                            };
                            let forget = model.clone();
                            let forget = Download::Forget(Rc::new(move |_, cx| {
                                Settings::update(cx, |s| {
                                    s.ai_custom_models.retain(|m| *m != forget);
                                    if s.ai_model == forget {
                                        s.ai_model.clear();
                                    }
                                })
                            }));
                            let mut actions = Vec::new();
                            if ai::is_download(&model) {
                                actions.push(model_download(&model));
                            }
                            if !ai::model_downloaded(&model) {
                                actions.push(forget);
                            }
                            menu_entry(
                                format!("ai-model-{model}"),
                                ai::model_name(&model),
                                detail,
                                actions,
                                cx,
                            )
                        })
                        .checked(checked)
                        .on_click(move |_, _, cx| {
                            let pick = pick.clone();
                            Settings::update(cx, |s| s.ai_model = pick)
                        }),
                    );
                }
                let (by_link, by_file) = (this.clone(), this.clone());
                menu.separator()
                    .item(
                        PopupMenuItem::new("Add Model from Link…")
                            .icon(Icon::new(IconName::Globe))
                            .on_click(move |_, window, cx| {
                                _ = by_link.update(cx, |this, cx| this.add_model_link(window, cx));
                            }),
                    )
                    .item(
                        PopupMenuItem::new("Add GGUF File…")
                            .icon(Icon::new(IconName::FolderOpen))
                            .on_click(move |_, window, cx| {
                                _ = by_file.update(cx, |this, cx| this.add_model_file(window, cx));
                            }),
                    )
            })
    }
}

impl EventEmitter<PaneEvent> for SettingsPanel {}

impl Focusable for SettingsPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Pane for SettingsPanel {
    fn kind(&self) -> &'static str {
        SETTINGS
    }

    fn icon(&self, _: &App) -> IconName {
        IconName::Settings
    }

    fn label(&self, _: &App) -> SharedString {
        "Settings".into()
    }

    fn dump(&self, _: &App) -> Value {
        json!({})
    }
}

thread_local! {
    /// The search's words while Settings renders, and its current section.
    static FILTER: std::cell::RefCell<(Vec<String>, &'static str, usize)> = const { std::cell::RefCell::new((Vec::new(), "", 0)) };
}

/// Whether a setting with these texts passes the search (and count it).
fn passes(texts: &[&str]) -> bool {
    FILTER.with(|filter| {
        let mut filter = filter.borrow_mut();
        let haystack = format!("{} {}", texts.join(" "), filter.1).to_lowercase();
        let ok = filter.0.iter().all(|word| haystack.contains(word.as_str()));
        if ok {
            filter.2 += 1;
        }
        ok
    })
}

fn filtering() -> bool {
    FILTER.with(|filter| !filter.borrow().0.is_empty())
}

/// One setting: name and description on the left, its control on the right.
fn setting_row(
    name: impl Into<SharedString>,
    description: impl Into<SharedString>,
    control: impl IntoElement,
    cx: &App,
) -> Div {
    let (name, description) = (name.into(), description.into());
    if !passes(&[name.as_ref(), description.as_ref()]) {
        return div();
    }
    row(name, description, control, cx)
}

/// A setting's row, whatever the search.
fn row(name: SharedString, description: SharedString, control: impl IntoElement, cx: &App) -> Div {
    h_flex()
        .w_full()
        .py_3()
        .gap_6()
        .justify_between()
        .border_b_1()
        .border_color(cx.theme().border)
        .child(
            // Wraps, so a long description never pushes the control out of view.
            v_flex()
                .flex_1()
                .min_w(px(200.))
                .gap_0p5()
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(name))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(description),
                ),
        )
        .child(control)
}

type MenuAction = Rc<dyn Fn(&mut Window, &mut App)>;

/// What the end of a download's menu entry offers.
enum Download {
    Get(MenuAction),
    Remove(MenuAction),
    /// Take it off the list (a custom model).
    Forget(MenuAction),
    /// Running: its progress.
    Busy(String),
}

/// A download's menu entry: its name, a muted detail, and at the end its
/// buttons (download, bin, forget), or the progress while it downloads.
fn menu_entry(
    id: String,
    name: impl Into<SharedString>,
    detail: &str,
    actions: Vec<Download>,
    cx: &App,
) -> Div {
    let muted = cx.theme().muted_foreground;
    let button = |suffix: &str, icon: IconName, tooltip: &'static str, action: MenuAction| {
        Button::new(SharedString::from(format!("{id}-{suffix}")))
            .xsmall()
            .ghost()
            .icon(Icon::new(icon))
            .tooltip(tooltip)
            .on_click(move |_, window, cx| {
                // Not the entry's own click (choosing it).
                cx.stop_propagation();
                action(window, cx);
                window.refresh();
            })
    };
    h_flex()
        .w_full()
        .gap_4()
        .justify_between()
        .child(
            // A long detail ends in an ellipsis rather than pushing the buttons out.
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .child(div().flex_shrink_0().child(name.into()))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(muted)
                        .child(detail.to_string()),
                ),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .gap_1()
                .children(actions.into_iter().map(|action| {
                    match action {
                        Download::Get(action) => {
                            button("get", IconName::Download, "Download", action).into_any_element()
                        }
                        Download::Remove(action) => {
                            button("remove", IconName::Trash, "Remove the download", action)
                                .into_any_element()
                        }
                        Download::Forget(action) => {
                            button("forget", IconName::Close, "Take off the list", action)
                                .into_any_element()
                        }
                        Download::Busy(progress) => div()
                            .text_xs()
                            .text_color(muted)
                            .child(progress)
                            .into_any_element(),
                    }
                })),
        )
}

/// A model's download button, bin, or progress (the runtime downloads
/// with it when missing).
fn model_download(model: &str) -> Download {
    use crate::backend::ai;
    let key = format!("ai-model-{model}");
    if let Some(progress) = crate::downloads::download_progress(&key) {
        return Download::Busy(progress);
    }
    let model = model.to_string();
    let name = ai::MODEL_PRESETS
        .iter()
        .find(|p| p.url == model)
        .map_or_else(|| ai::model_name(&model), |p| p.name.to_string());
    if ai::model_downloaded(&model) {
        Download::Remove(Rc::new(move |window, cx| {
            if let Err(err) = ai::remove_model(&model) {
                crate::toast::push(window, format!("Could not remove {name}: {err}"), cx);
            }
        }))
    } else {
        Download::Get(Rc::new(move |window, cx| {
            let mut config = Settings::get(cx).ai_config();
            config.model = model.clone();
            crate::downloads::start_download(
                key.clone(),
                name.clone(),
                window,
                cx,
                move |cancel, progress| ai::install(&config, cancel, progress),
            )
        }))
    }
}

/// Put a custom model on the list and choose it.
fn add_custom_model(model: String, cx: &mut App) {
    Settings::update(cx, |s| {
        if !s.ai_custom_models.contains(&model) {
            s.ai_custom_models.push(model.clone());
        }
        s.ai_model = model;
    });
}

/// The downloaded formatters: a menu of every kit with its state.
fn render_formatters() -> impl IntoElement {
    let kits = crate::backend::format::kits();
    let downloaded = kits.iter().filter(|kit| kit.is_installed()).count();
    Button::new("formatters")
        .small()
        .outline()
        .label(format!("{downloaded} of {} downloaded", kits.len()))
        .icon(Icon::new(IconName::ChevronDown))
        .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
            for &kit in crate::backend::format::kits() {
                menu = menu.item(PopupMenuItem::element(move |_, cx| {
                    let key = format!("formatter-{}", kit.name);
                    let installed = kit.is_installed();
                    let detail = format!(
                        "{} · {}",
                        kit.formats,
                        if installed { kit.version() } else { kit.size }
                    );
                    let download = if let Some(progress) = crate::downloads::download_progress(&key)
                    {
                        Download::Busy(progress)
                    } else if installed {
                        Download::Remove(Rc::new(move |window, cx| {
                            if let Err(err) = crate::backend::format::remove(kit) {
                                crate::toast::push(
                                    window,
                                    format!("Could not remove {}: {err}", kit.name),
                                    cx,
                                );
                            }
                        }))
                    } else {
                        let key = key.clone();
                        Download::Get(Rc::new(move |window, cx| {
                            crate::downloads::start_download(
                                key.clone(),
                                kit.name,
                                window,
                                cx,
                                move |cancel, progress| {
                                    crate::backend::format::install(kit, cancel, progress)
                                },
                            )
                        }))
                    };
                    menu_entry(key, kit.name, &detail, vec![download], cx)
                }));
            }
            menu
        })
}

fn choice<T: Copy + PartialEq + 'static>(
    id: &'static str,
    label: &'static str,
    value: T,
    current: T,
    set: fn(&mut Settings, T),
) -> Button {
    Button::new(id)
        .small()
        .label(label)
        .map(|button| {
            if value == current {
                button.primary()
            } else {
                button.outline()
            }
        })
        .on_click(move |_, _, cx| Settings::update(cx, |settings| set(settings, value)))
}

/// A setting switched on or off.
fn toggle(
    name: &'static str,
    description: impl Into<SharedString>,
    id: &'static str,
    on: bool,
    set: fn(&mut Settings, bool),
    cx: &App,
) -> Div {
    let switch = Switch::new(id).checked(on).on_click(move |checked, _, cx| {
        let checked = *checked;
        Settings::update(cx, |s| set(s, checked))
    });
    setting_row(name, description, switch, cx)
}

/// A number stepped down or up (`step` with `false` or `true`) by two
/// buttons, shown between them `width` wide; `after` runs on each step.
fn stepper(
    id: &'static str,
    value: String,
    width: Pixels,
    step: fn(&mut Settings, bool),
    after: fn(&App),
) -> impl IntoElement {
    let button = |suffix: &'static str, icon: IconName, up: bool| {
        Button::new(SharedString::from(format!("{id}-{suffix}")))
            .small()
            .outline()
            .icon(Icon::new(icon))
            .on_click(move |_, _, cx| {
                Settings::update(cx, |s| step(s, up));
                after(cx);
            })
    };
    h_flex()
        .gap_2()
        .items_center()
        .child(button("less", IconName::Minus, false))
        .child(div().w(width).text_center().text_sm().child(value))
        .child(button("more", IconName::Plus, true))
}

impl Render for SettingsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_preset_rows(window, cx);
        let settings = Settings::get(cx).clone();
        let words: Vec<String> = self
            .search_input()
            .read(cx)
            .value()
            .to_lowercase()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        FILTER.with(|filter| *filter.borrow_mut() = (words, "", 0));

        let sidebar = h_flex()
            .gap_1()
            .child(choice(
                "side-left",
                "Left",
                SidebarSide::Left,
                settings.sidebar_position,
                |s, v| s.sidebar_position = v,
            ))
            .child(choice(
                "side-right",
                "Right",
                SidebarSide::Right,
                settings.sidebar_position,
                |s, v| s.sidebar_position = v,
            ));
        let font_size = stepper(
            "font",
            format!("{}", settings.editor_font_size),
            px(32.),
            |s, up| {
                s.editor_font_size = if up {
                    (s.editor_font_size + 1.).min(32.)
                } else {
                    (s.editor_font_size - 1.).max(8.)
                }
            },
            |_| {},
        );

        let body = if self.shortcuts {
            v_flex()
                .id("shortcuts")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px_2()
                .pb_4()
                .when(!filtering(), |this| {
                    this.child(div().pb_2().text_xs().text_color(cx.theme().muted_foreground).child(
                        "Point at a command to change its keys. In a terminal, a plain Ctrl+letter goes to the program running there.",
                    ))
                })
                .child(self.render_shortcuts(&settings, cx))
        } else {
            v_flex()
                .id("settings")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .child(
                    v_flex()
                        .w_full()
                        .px_2()
                        .child(section_title("Appearance", cx))
                        .child(setting_row("Theme", "Colours of the whole window.", self.render_theme_menu(&settings, cx), cx))
                        .child(setting_row(
                            "Sidebar position",
                            "Which side of the groups the Explorer, Search, Source Control and Extensions sit on.",
                            sidebar,
                            cx,
                        ))
                        .child(section_title("Editor", cx))
                        .child(setting_row("Font family", "Editor and terminal font; empty for the theme's monospace font.", div().w(px(260.)).child(Input::new(&self.font_family).small()), cx))
                        .child(setting_row("Font size", "Text size in file and terminal tabs, in pixels.", font_size, cx))
                        .child(toggle("Line numbers", "Show line numbers in the gutter.", "line-numbers", settings.line_numbers, |s, v| s.line_numbers = v, cx))
                        .child(toggle("Soft wrap", "Wrap long lines at the edge of the editor.", "soft-wrap", settings.soft_wrap, |s, v| s.soft_wrap = v, cx))
                        .child(toggle("Breadcrumbs", "Show the file's path over a file tab; each part opens a list of its folder.", "breadcrumbs", settings.breadcrumbs, |s, v| s.breadcrumbs = v, cx))
                        .child(toggle(
                            "Format on save",
                            format!(
                                "Saving formats the file first, with the formatter {} uses: an installed one, else one den downloaded.",
                                crate::keymap::with_keys("Format Document", &crate::FormatDocument, cx)
                            ),
                            "format-on-save",
                            settings.format_on_save,
                            |s, v| s.format_on_save = v,
                            cx,
                        ))
                        .child(setting_row(
                            "Downloaded formatters",
                            "Formatters den downloaded into its data folder because they were not installed. A removed one is offered again the next time Format Document needs it.",
                            render_formatters(),
                            cx,
                        ))
                        .child(section_title("Source Control", cx))
                        .child(setting_row(
                            "Commit with nothing staged",
                            "Ask whether to stage every change and commit it, always do, or never (commit nothing).",
                            h_flex()
                                .gap_1()
                                .child(choice("smart-ask", "Ask", crate::settings::SmartCommit::Ask, settings.smart_commit, |s, v| s.smart_commit = v))
                                .child(choice("smart-always", "Always", crate::settings::SmartCommit::Always, settings.smart_commit, |s, v| s.smart_commit = v))
                                .child(choice("smart-never", "Never", crate::settings::SmartCommit::Never, settings.smart_commit, |s, v| s.smart_commit = v)),
                            cx,
                        ))
                        .child(section_title("AI", cx))
                        .child(setting_row(
                            "Engine",
                            "Where Generate Commit Message's model runs: on this PC (llama.cpp), or a command of your own such as Claude Code's claude -p.",
                            h_flex()
                                .gap_1()
                                .child(choice("ai-local", "Local", Engine::Local, settings.ai_engine, |s, v| s.ai_engine = v))
                                .child(choice("ai-command", "Command", Engine::Command, settings.ai_engine, |s, v| s.ai_engine = v)),
                            cx,
                        ))
                        .when(settings.ai_engine == Engine::Command, |list| {
                            list.child(setting_row(
                                "Command",
                                "Run in the repository with the prompt on its input; what it prints is the message. Edit the model, effort or program here, or go back to den's default.",
                                {
                                    let input = self.ai_command.clone();
                                    h_flex()
                                        .gap_1()
                                        .child(div().w(px(360.)).child(Input::new(&input).small()))
                                        .child(
                                            Button::new("ai-command-reset")
                                                .small()
                                                .ghost()
                                                .label("Reset")
                                                .disabled(settings.ai_config().command == crate::backend::ai::DEFAULT_COMMAND)
                                                .on_click(move |_, window, cx| {
                                                    input.update(cx, |input, cx| {
                                                        input.set_value(crate::backend::ai::DEFAULT_COMMAND, window, cx)
                                                    });
                                                    Settings::update(cx, |s| s.ai_command = String::new());
                                                }),
                                        )
                                },
                                cx,
                            ))
                        })
                        .when(settings.ai_engine == Engine::Local, |list| list
                        .child(setting_row(
                            "Model",
                            "The local model Generate Commit Message runs (llama.cpp, downloaded once on first use into den's data folder). Add your own GGUF model by link or file.",
                            self.render_ai_model(&settings, cx),
                            cx,
                        ))
                        .child(setting_row(
                            "Runtime",
                            "llama.cpp, which runs the model (about 100 MB); downloaded again on next use when removed.",
                            if crate::backend::ai::runtime_downloaded() {
                                Button::new("ai-runtime-remove")
                                    .small()
                                    .ghost()
                                    .icon(Icon::new(IconName::Trash))
                                    .label("Remove")
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        if let Err(err) = crate::backend::ai::remove_runtime() {
                                            crate::toast::push(window, format!("Could not remove the AI runtime: {err}"), cx);
                                        }
                                        cx.notify();
                                    }))
                                    .into_any_element()
                            } else {
                                div().text_xs().text_color(cx.theme().muted_foreground).child("not downloaded").into_any_element()
                            },
                            cx,
                        ))
                        .child(setting_row(
                            "Context size",
                            "Tokens the model reads at once; bigger fits larger changes in one go but needs more memory.",
                            stepper(
                                "ai-ctx",
                                format!("{}K", settings.ai_context_size / 1024),
                                px(64.),
                                |s, up| s.ai_context_size = if up { (s.ai_context_size * 2).min(131_072) } else { (s.ai_context_size / 2).max(2048) },
                                |_| {},
                            ),
                            cx,
                        ))
                        .child(toggle("Use the GPU", "Run the model on the graphics card (Vulkan); it falls back to the CPU when the card cannot.", "ai-gpu", settings.ai_gpu, |s, v| s.ai_gpu = v, cx)))
                        .child(toggle("Style from history", "On first use in a repository, derive its commit style from the history and save it as .den/commit-style.md (edit it there).", "ai-derive", settings.ai_derive_style, |s, v| s.ai_derive_style = v, cx))
                        .child(section_title("Tabs", cx))
                        .child(toggle("Close buttons", "Show a close button on each tab (a middle-click closes a tab either way).", "tab-close", settings.tab_close_button, |s, v| s.tab_close_button = v, cx))
                        .child(setting_row(
                            "File tab limit",
                            "File tabs a group keeps. Past it, opening a file closes the one looked at longest ago, unless it has unsaved changes.",
                            stepper(
                                "max-file-tabs",
                                match settings.max_file_tabs {
                                    0 => "Off".into(),
                                    n => n.to_string(),
                                },
                                px(40.),
                                // Off goes straight to 10, not through 1, 2, …
                                |s, up| s.max_file_tabs = match (s.max_file_tabs, up) {
                                    (0, true) => 10,
                                    (n, true) => (n + 1).min(100),
                                    (n, false) => n.saturating_sub(1),
                                },
                                |_| {},
                            ),
                            cx,
                        ))
                        .child(toggle("Maximize over the sidebar", "A maximized group (or one shown as tiles) covers the sidebar as well; off, it covers only the groups.", "maximize-sidebar", settings.maximize_covers_sidebar, |s, v| s.maximize_covers_sidebar = v, cx))
                        .child(section_title("Notifications", cx))
                        .child(toggle("Notifications", "When a terminal's program wants you (an agent finished or waits for input, a bell) while you look at another tab or window.", "notifications", settings.notifications, |s, v| s.notifications = v, cx))
                        .child(toggle("Toast", "A message in the window's corner; click it to go to the tab.", "notify-toast", settings.notify_toast, |s, v| s.notify_toast = v, cx))
                        .child(toggle("Tab mark", "A dot on the tab until you look at it.", "notify-tab", settings.notify_tab, |s, v| s.notify_tab = v, cx))
                        .child(toggle("Sound", "A sound for a finished turn or a question, picked below.", "notify-sound", settings.notify_sound, |s, v| s.notify_sound = v, cx))
                        .child(toggle(if crate::ui::COMMAND_KEY { "Dock" } else { "Taskbar" }, if crate::ui::COMMAND_KEY { "Bounce the Dock icon while the window is in the background." } else { "Flash the taskbar button while the window is in the background." }, "notify-taskbar", settings.notify_taskbar, |s, v| s.notify_taskbar = v, cx))
                        .child(setting_row(
                            "Tab strip buttons",
                            "The built-in buttons on each tab strip; presets show by their pin. Also in each group's ⋮ menu. Dev server opens the project's own (a vite.config port, a package.json script, launchSettings.json, …).",
                            h_flex()
                                .gap_1()
                                .child(strip_toggle("strip-shell", "Shell", settings.group_buttons.shell, |b| b.shell = !b.shell))
                                .child(strip_toggle("strip-dev-server", "Dev server", settings.group_buttons.dev_server, |b| b.dev_server = !b.dev_server))
                                .child(strip_toggle("strip-split", "Split", settings.group_buttons.split, |b| b.split = !b.split))
                                .child(strip_toggle("strip-maximize", "Maximize", settings.group_buttons.maximize, |b| b.maximize = !b.maximize))
                                .child(strip_toggle("strip-tiles", "Tiles", settings.group_buttons.tiles, |b| b.tiles = !b.tiles)),
                            cx,
                        ))
                        .child(setting_row(
                            "Sounds",
                            "For a finished turn, and for a question or a permission. Click ▶ to hear one.",
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(sound_picker("sound-done", "Done", settings.notify_sound_done.clone(), |s, v| s.notify_sound_done = v))
                                .child(sound_picker("sound-input", "Input", settings.notify_sound_input.clone(), |s, v| s.notify_sound_input = v)),
                            cx,
                        ))
                        .child(setting_row(
                            "Volume",
                            "Of the notification sounds.",
                            stepper(
                                "volume",
                                format!("{}%", settings.notify_volume),
                                px(48.),
                                |s, up| s.notify_volume = if up { (s.notify_volume + 10).min(100) } else { s.notify_volume.saturating_sub(10) },
                                |cx| {
                                    let s = Settings::get(cx);
                                    crate::sound::play_named(&s.notify_sound_done, s.notify_volume);
                                },
                            ),
                            cx,
                        ))
                        .child(section_title("Terminal", cx))
                        .child(setting_row("Shell", "For new terminals; wsl or wsl -d Ubuntu for a WSL shell. Left empty, a folder inside WSL opens its terminals there. TERM_SHELL in the environment overrides the automatic choice.", div().w(px(260.)).child(Input::new(&self.shell).small()), cx))
                        .child(setting_row(
                            "Scrollback",
                            "Lines a terminal keeps above the screen, for new terminals.",
                            stepper(
                                "scrollback",
                                settings.scrollback.to_string(),
                                px(64.),
                                |s, up| s.scrollback = if up { (s.scrollback + 1000).min(200_000) } else { s.scrollback.saturating_sub(1000).max(1000) },
                                |_| {},
                            ),
                            cx,
                        )),
                )
                // Second, so the group menu's Edit Presets can scroll to them.
                .child(
                    v_flex()
                        .w_full()
                        .px_2()
                        .pb_4()
                        .child(preset_section(
                            "Terminal Presets",
                            "Programs a tab-strip button starts in a new terminal: a dev server, a script. The plain shell has its own button.",
                            self.render_presets(Kind::Terminals, false, cx),
                            cx,
                        ))
                        .child(preset_section(
                            "Agent Presets",
                            "Coding agents, started in a shell like terminal presets but opening where agents go, so a group can be the default for agents apart from terminals. Pinned presets get their own button; click a preset's mark for another colour.",
                            self.render_presets(Kind::Agents, false, cx),
                            cx,
                        ))
                        .child(preset_section(
                            "Link Presets",
                            "Pages a tab-strip button opens in your browser, on the strips that take terminals: a dev server, docs.",
                            self.render_presets(Kind::Terminals, true, cx),
                            cx,
                        )),
                )
        };
        let empty = FILTER.with(|filter| filter.borrow().2 == 0) && filtering();
        let this = cx.weak_entity();
        let tabs = TabBar::new("settings-tabs")
            .underline()
            .px_2()
            .selected_index(self.shortcuts as usize)
            .child("Settings")
            .child("Keyboard Shortcuts")
            .on_click(move |ix, window, cx| {
                _ = this.update(cx, |this, cx| this.show_shortcuts(*ix == 1, window, cx))
            });
        v_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .gap_2()
            .child(div().flex_none().child(tabs))
            .child(
                div()
                    .flex_none()
                    .px_2()
                    .child(Input::new(&self.search_input()).small()),
            )
            .when(empty, |this| {
                this.child(
                    div()
                        .px_2()
                        .py_4()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(if self.shortcuts {
                            "No shortcuts match."
                        } else {
                            "No settings match."
                        }),
                )
            })
            .child(body)
    }
}

/// A sound picked from den's list in a menu, with a button to hear it.
fn sound_picker(
    id: &'static str,
    label: &'static str,
    current: String,
    set: fn(&mut Settings, String),
) -> impl IntoElement {
    let name = crate::sound::SOUNDS
        .iter()
        .find(|(s, ..)| *s == current)
        .map_or("None", |(_, name, _)| *name);
    let hear = current.clone();
    h_flex()
        .gap_1()
        .items_center()
        .child(div().text_xs().child(label))
        .child(
            Button::new(id)
                .small()
                .outline()
                .label(name)
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu.item(
                        PopupMenuItem::new("None")
                            .checked(current == "none")
                            .on_click(move |_, _, cx| {
                                Settings::update(cx, |s| set(s, "none".into()))
                            }),
                    );
                    for (sound, name, _) in crate::sound::SOUNDS {
                        menu = menu.item(
                            PopupMenuItem::new(*name)
                                .checked(current == *sound)
                                .on_click(move |_, _, cx| {
                                    Settings::update(cx, |s| set(s, sound.to_string()));
                                    crate::sound::play_named(
                                        sound,
                                        Settings::get(cx).notify_volume,
                                    );
                                }),
                        );
                    }
                    menu
                }),
        )
        .child(
            Button::new(SharedString::from(format!("{id}-play")))
                .small()
                .ghost()
                .icon(Icon::new(IconName::Play))
                .tooltip("Hear it")
                .on_click(move |_, _, cx| {
                    crate::sound::play_named(&hear, Settings::get(cx).notify_volume)
                }),
        )
}

/// A tab-strip button switched on or off in Settings.
fn strip_toggle(
    id: &'static str,
    label: &'static str,
    on: bool,
    flip: fn(&mut crate::settings::GroupButtons),
) -> Button {
    Button::new(id)
        .small()
        .label(label)
        .map(|b| if on { b.primary() } else { b.outline() })
        .on_click(move |_, _, cx| Settings::update(cx, |s| flip(&mut s.group_buttons)))
}

fn section_title(title: &'static str, cx: &App) -> Div {
    FILTER.with(|filter| filter.borrow_mut().1 = title);
    // While searching, rows show without their section titles.
    if filtering() {
        return div();
    }
    div()
        .pt_5()
        .pb_1()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(cx.theme().muted_foreground)
        .child(title.to_uppercase())
}

/// Change command `id`'s keys, starting from the ones it has; set back to
/// its defaults, the change is forgotten.
fn set_keys(id: &str, change: impl FnOnce(&mut Vec<String>), cx: &mut App) {
    let Some(command) = crate::keymap::commands(cx).iter().find(|c| c.id == id) else {
        return;
    };
    let defaults = command.defaults.clone();
    let mut keys = Settings::get(cx)
        .keybindings
        .get(id)
        .cloned()
        .unwrap_or_else(|| defaults.clone());
    change(&mut keys);
    Settings::update(cx, |s| {
        if keys == defaults {
            s.keybindings.remove(id);
        } else {
            s.keybindings.insert(id.to_string(), keys);
        }
    });
}

/// One command's row in Keyboard Shortcuts, read before the controls are made.
struct ShortcutRow {
    id: String,
    /// The heading it is listed under (`File`), from its title.
    category: SharedString,
    /// Its title without the category.
    name: SharedString,
    /// Where it works when not everywhere (`In a terminal`).
    context: &'static str,
    /// The other commands with one of its keys, where it works.
    clashes: Vec<String>,
    /// Each key with its keycaps, a list per keystroke; `None` for keys den
    /// can't read.
    keys: Vec<(String, Option<Vec<Vec<String>>>)>,
    changed: bool,
}

/// The theme's colours a shortcut row uses, read once.
#[derive(Clone, Copy)]
struct ShortcutColors {
    border: Hsla,
    cap: Hsla,
    muted: Hsla,
    hover: Hsla,
    ring: Hsla,
    danger: Hsla,
    warning: Hsla,
    primary: Hsla,
}

/// Keys as keycaps: `Ctrl` + `Shift` + `P`, a chord's keystrokes apart.
fn keycaps(strokes: &[Vec<String>], colors: ShortcutColors) -> Div {
    let cap = |label: &str| {
        div()
            .h(px(20.))
            .min_w(px(20.))
            .px_1p5()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .border_1()
            .border_b_2()
            .border_color(colors.border)
            .bg(colors.cap)
            .text_xs()
            .child(label.to_string())
    };
    h_flex().gap_2().children(strokes.iter().map(|stroke| {
        h_flex()
            .gap_0p5()
            .items_center()
            .children(stroke.iter().enumerate().flat_map(|(ix, key)| {
                let plus = (ix > 0).then(|| {
                    div()
                        .text_xs()
                        .text_color(colors.muted)
                        .child("+")
                        .into_any_element()
                });
                plus.into_iter().chain([cap(key).into_any_element()])
            }))
    }))
}

impl SettingsPanel {
    /// Every command with its keys, by category: point at one to change,
    /// remove or reset its keys, as in VS Code's Keyboard Shortcuts.
    fn render_shortcuts(&self, settings: &Settings, cx: &mut Context<Self>) -> Div {
        use crate::keymap::{context_label, normalize, shown_caps};
        let commands = crate::keymap::commands(cx);
        let keys_of = |c: &crate::keymap::Command| {
            settings
                .keybindings
                .get(&c.id)
                .unwrap_or(&c.defaults)
                .clone()
        };
        // Which commands each key runs, where it works, to tell of a key bound twice.
        let mut owners: std::collections::HashMap<(Option<&str>, String), Vec<&str>> =
            Default::default();
        for command in commands {
            for keys in keys_of(command) {
                owners
                    .entry((command.context, normalize(&keys)))
                    .or_default()
                    .push(&command.title);
            }
        }
        let mut rows = Vec::new();
        for command in commands {
            let keys = keys_of(command);
            let mut clashes: Vec<String> = keys
                .iter()
                .flat_map(|k| owners[&(command.context, normalize(k))].iter())
                .filter(|t| **t != command.title)
                .map(|t| t.to_string())
                .collect();
            clashes.sort_unstable();
            clashes.dedup();
            let keys: Vec<_> = keys
                .into_iter()
                .map(|k| (k.clone(), shown_caps(&k, cx)))
                .collect();
            // Searched as written and as shown: `ctrl+shift+p`, `Ctrl+Shift+P`.
            let shown = keys
                .iter()
                .filter_map(|(_, caps)| caps.as_ref())
                .flatten()
                .map(|stroke| stroke.join("+"))
                .collect::<Vec<_>>()
                .join(" ");
            let raw = keys
                .iter()
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let context = command.context.map_or("", context_label);
            if passes(&[&command.title, &command.id, context, &shown, &raw]) {
                let (category, name) = command
                    .title
                    .split_once(": ")
                    .unwrap_or(("General", &command.title));
                rows.push(ShortcutRow {
                    id: command.id.clone(),
                    category: category.to_string().into(),
                    name: name.to_string().into(),
                    context,
                    clashes,
                    keys,
                    changed: settings.keybindings.contains_key(&command.id),
                });
            }
        }

        let theme = cx.theme();
        let colors = ShortcutColors {
            border: theme.border,
            cap: theme.secondary,
            muted: theme.muted_foreground,
            hover: theme.list_hover,
            ring: theme.ring,
            danger: theme.danger,
            warning: theme.warning,
            primary: theme.primary,
        };
        let mut list = v_flex().w_full();
        let mut category = SharedString::default();
        for row in rows {
            if row.category != category {
                category = row.category.clone();
                list = list.child(
                    div()
                        .pt_3()
                        .pb_1()
                        .px_2()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.muted)
                        .child(category.clone()),
                );
            }
            list = list.child(self.shortcut_row(row, colors, cx));
        }
        list
    }

    fn shortcut_row(
        &self,
        row: ShortcutRow,
        colors: ShortcutColors,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let ShortcutRow {
            id,
            name,
            context,
            clashes,
            keys,
            changed,
            ..
        } = row;
        let group = SharedString::from(format!("shortcut-{id}"));
        let on_hover = |element: Div| {
            element
                .invisible()
                .group_hover(group.clone(), |this| this.visible())
        };
        let recording = self.recording.as_ref().filter(|r| r.id == id);

        let about = h_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .items_center()
            .child(div().flex_none().text_sm().child(name))
            .when(changed, |this| {
                this.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(colors.primary)
                        .child("Modified"),
                )
            })
            .when(!context.is_empty(), |this| {
                this.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(colors.muted)
                        .child(context),
                )
            })
            .when(!clashes.is_empty(), |this| {
                this.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(colors.warning)
                        .child(format!("Same keys as {}", clashes.join(", "))),
                )
            })
            // The id settings.json knows it by.
            .child(on_hover(
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(colors.muted)
                    .child(id.clone()),
            ));

        let keys_side = if let Some(recording) = recording {
            let typed: Vec<Vec<String>> = recording
                .strokes
                .iter()
                .filter_map(|s| crate::keymap::shown_caps(s, cx))
                .flatten()
                .collect();
            h_flex()
                .flex_none()
                .gap_3()
                .items_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(colors.muted)
                        .child("Enter to keep, Esc to cancel"),
                )
                .child(if typed.is_empty() {
                    div().text_xs().child("Type the keys…")
                } else {
                    keycaps(&typed, colors)
                })
        } else {
            let remove = |ix: usize| {
                let id = id.clone();
                Button::new(SharedString::from(format!("key-{id}-{ix}-remove")))
                    .xsmall()
                    .ghost()
                    .icon(Icon::new(IconName::X))
                    .tooltip("Remove these keys")
                    .on_click(move |_, _, cx| {
                        set_keys(
                            &id,
                            |list| _ = (ix < list.len()).then(|| list.remove(ix)),
                            cx,
                        )
                    })
            };
            let actions = h_flex()
                .gap_0p5()
                .child(
                    Button::new(SharedString::from(format!("key-{id}-change")))
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(IconName::Pencil))
                        .tooltip("Change the keys")
                        .on_click(cx.listener({
                            let id = id.clone();
                            move |this, _, window, cx| this.record(id.clone(), window, cx)
                        })),
                )
                .when(changed, |this| {
                    let id = id.clone();
                    this.child(
                        Button::new(SharedString::from(format!("key-{id}-reset")))
                            .xsmall()
                            .ghost()
                            .icon(Icon::new(IconName::RotateCcw))
                            .tooltip("Back to the default keys")
                            .on_click(move |_, _, cx| {
                                Settings::update(cx, |s| _ = s.keybindings.remove(&id))
                            }),
                    )
                });
            h_flex()
                .flex_none()
                .gap_1()
                .items_center()
                .when(keys.is_empty(), |this| {
                    this.child(
                        div()
                            .px_2()
                            .text_xs()
                            .text_color(colors.muted)
                            .child("No keys"),
                    )
                })
                .children(keys.into_iter().enumerate().map(|(ix, (raw, caps))| {
                    let binding = match caps {
                        Some(caps) => keycaps(&caps, colors),
                        None => div()
                            .text_xs()
                            .text_color(colors.danger)
                            .child(format!("{raw} (not read)")),
                    };
                    h_flex()
                        .items_center()
                        .child(binding)
                        .child(on_hover(div().child(remove(ix))))
                }))
                .child(on_hover(actions))
        };

        h_flex()
            .id(SharedString::from(format!("shortcut-row-{id}")))
            .group(group.clone())
            .w_full()
            .min_h(px(34.))
            .px_2()
            .gap_4()
            .rounded(px(4.))
            .items_center()
            .map(|this| match recording {
                Some(_) => this.border_1().border_color(colors.ring).bg(colors.hover),
                None => this.hover(|this| this.bg(colors.hover)),
            })
            // A double click changes the keys, as in VS Code.
            .on_click(cx.listener({
                let id = id.clone();
                move |this, event: &ClickEvent, window, cx| {
                    if event.click_count() == 2 {
                        this.record(id.clone(), window, cx);
                    }
                }
            }))
            .child(about)
            .child(keys_side)
    }
}

/// Ask, then put a section's presets (`kind`) back to den's defaults; the
/// other sections' stay as they are.
fn confirm_reset_presets(kind: Kind, section: &'static str, window: &mut Window, cx: &mut App) {
    use gpui_kit::component::WindowExt as _;
    window.open_alert_dialog(cx, move |dialog, _, _| {
        dialog
            .title("Reset Presets")
            .description(format!(
                "Replace your {section} presets with den's defaults? Presets you added are removed."
            ))
            .show_cancel(true)
            .on_ok(move |_, _, cx| {
                Settings::update(cx, |s| {
                    s.presets.retain(|p| p.kind() != kind);
                    s.presets.extend(
                        crate::settings::default_presets()
                            .into_iter()
                            .filter(|p| p.kind() == kind),
                    );
                });
                true
            })
    });
}

fn preset_section(title: &'static str, description: &'static str, list: Div, cx: &App) -> Div {
    if !passes(&[title, description]) {
        return v_flex();
    }
    v_flex()
        .w_full()
        .py_3()
        .gap_2()
        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(description),
        )
        .child(list)
}

#[cfg(test)]
mod tests {
    use super::{heading_offset, slug};

    #[test]
    fn slugs_follow_github() {
        assert_eq!(
            slug("Shared plugintest scenarios"),
            "shared-plugintest-scenarios"
        );
        assert_eq!(
            slug("TopBar.cpp split, Look owns the colours"),
            "topbarcpp-split-look-owns-the-colours"
        );
        assert_eq!(slug("DKCircuit: dense solvers"), "dkcircuit-dense-solvers");
        assert_eq!(
            slug("Model and engine into core/dsp"),
            "model-and-engine-into-coredsp"
        );
    }

    #[test]
    fn anchors_find_their_heading_and_not_the_table_naming_it() {
        let source = "# Plan\n\n| # | Refactor |\n|---|---|\n| 1 | [One `two`](#one-two) |\n\n## One `two`\n\nBody.\n\n## Again\n\n## Again\n";
        let rendered = "Plan\n1 One two\nOne two\nBody.\nAgain\nAgain\n";
        assert_eq!(heading_offset(source, rendered, "one-two"), Some(15));
        assert_eq!(heading_offset(source, rendered, "again"), Some(29));
        assert_eq!(heading_offset(source, rendered, "again-1"), Some(35));
        assert_eq!(heading_offset(source, rendered, "One%20two"), Some(15));
        assert_eq!(heading_offset(source, rendered, "missing"), None);
    }
}
