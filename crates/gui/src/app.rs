//! Application state and top-level frame: the open files and the settings,
//! which nearly every concern reads, and a part for each concern, kept in
//! the module that owns it. Other modules extend `App` where they need
//! more than their own part; this module drives the frame loop.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use crate::config::Config;
use eframe::egui;
use tgradish_core::backend::Backend;
use tgradish_core::clipboard::Pasted;
use tgradish_core::ffmpeg::FfmpegChoice;
use tgradish_core::paths;
use tgradish_core::presets::Presets;

use crate::Launch;
use crate::about::about;
use crate::banner::{Action, Banner, Message, Subject};
use crate::ffmpeg::Ffmpeg;
use crate::files::Picker;
use crate::fonts::fonts;
use crate::item::{Conversion, Item};
use crate::jobs::{Job, failure};
use crate::keys::direct_scrolling;
use crate::l10n::{Text, fl, later};
use crate::outputs::Outputs;
use crate::preview::Preview;
#[cfg(all(unix, not(target_os = "macos")))]
use crate::toplevel_icon;
use crate::work::{Work, release};
use crate::{inspect, instance, preset_dialogs, session, settings_dialog, system, theme, widgets};

/// How many items keep their big frames: the selected one and the last few.
const FRAMES_HELD: usize = 3;
/// How wide the list of files starts, and the least it narrows to.
const FILES_WIDTH: f32 = 410.0;
pub(crate) const NARROWEST_LIST: f32 = 260.0;
/// The share of the height beside the list the preview starts with.
pub(crate) const PREVIEW_SHARE: f32 = 0.56;

/// Where the session is kept, if anywhere.
pub(crate) fn session_path() -> Option<PathBuf> {
    paths::state_dir().map(|dir| dir.join("session.json"))
}

/// The GUI. Its own fields are what nearly every concern reads and
/// changes: the settings and presets, the files open and the one picked,
/// and what is said; the rest is each concern's part, which its module
/// owns, and which a method that touches no other takes alone.
pub(crate) struct App {
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) config: Config,
    pub(crate) presets: Presets,
    /// Where the user's presets are kept, and saved to: none in tests,
    /// unless one gives a folder.
    pub(crate) presets_dir: Option<PathBuf>,
    pub(crate) items: Vec<Item>,
    pub(crate) next_id: u64,
    pub(crate) selected: Option<u64>,
    /// Items selected lately, the latest first, which keep their frames.
    pub(crate) recent: VecDeque<u64>,
    /// The conversions waiting, and what reading inputs went by.
    pub(crate) work: Work,
    /// What is known of where results go.
    pub(crate) outputs: Outputs,
    /// The ffmpeg the command line gave, and the one found.
    pub(crate) ffmpeg: Ffmpeg,
    /// What the preview shows, and how tall it is.
    pub(crate) preview: Preview,
    /// The system's file dialogs, one open at a time.
    pub(crate) picker: Picker,
    /// The GUI's own dialogs, and what is typed in them.
    pub(crate) dialogs: Dialogs,
    /// The theme, scale, accent and motion applied, as they change.
    pub(crate) look: theme::Look,
    /// Where and when the session is kept, and the window's layout in it.
    pub(crate) keeping: session::Keeping,
    /// What GUIs started while this one runs hand it.
    pub(crate) handover: instance::Handover,
    /// The system's fonts for what tgradish's own lack.
    pub(crate) fonts: crate::fonts::Fonts,
    /// What is said along the bottom.
    pub(crate) banner: Banner,
    /// Files removed a moment ago, which may be put back.
    pub(crate) removed: Option<Removed>,
    /// What is known across frames of edits to files' settings.
    pub(crate) edits: crate::history::Edits,
    /// The settings as they were before Settings put them back to their
    /// defaults a moment ago, which may be put back.
    pub(crate) settings_reset: Option<Config>,
    /// What the bar under the preview keeps between frames.
    pub(crate) bar: crate::actions::Bar,
    /// Keys, a paste and files dropped, as they come.
    pub(crate) input: crate::keys::Input,
    /// How the list of files is shown.
    pub(crate) list: crate::files::List,
    /// The window's icon on Wayland, kept while the window shows it.
    #[cfg(all(unix, not(target_os = "macos")))]
    pub(crate) _toplevel_icon: Option<toplevel_icon::ToplevelIcon>,
}

impl App {
    /// The GUI as `launch` starts it, keeping the session in `session`
    /// where it is the one to, and hearing from the GUIs started after it
    /// on `listener`.
    pub(crate) fn new(
        launch: Launch,
        session: Option<session::Store>,
        listener: Option<instance::Listener>,
    ) -> App {
        let config_path = launch.config_path.or_else(Config::default_path);
        let (config, unreadable) = match config_path.as_deref() {
            Some(path) => load_config(path),
            None => (Config::default(), None),
        };
        // before anything is said
        crate::l10n::choose(config.gui.language.as_deref());
        let mut app = App::with(config, config_path, Presets::builtin());
        app.ffmpeg.given = (launch.ffmpeg_choice, launch.ffmpeg_path);
        app.start(unreadable, tgradish_core::presets::user_dir());
        if let Some(store) = session {
            app.resume(store);
        }
        app.handover.listener = listener;
        app.add(launch.files);
        app
    }

    /// Says why the settings couldn't be read, where `unreadable` gives
    /// why, and reads the presets in `presets_dir`, as the GUI starts.
    fn start(&mut self, unreadable: Option<tgradish_core::Error>, presets_dir: Option<PathBuf>) {
        if let Some(err) = unreadable {
            self.say(settings_unreadable(later!("settings-unreadable"), &err));
        }
        self.presets_dir = presets_dir;
        self.reload_presets();
    }

    /// Opens the files of last time from the session at `path`, unless the
    /// settings say not to, and keeps the session there from now on. A
    /// second instance started while another has the session, which it
    /// couldn't hand its files to, starts empty and keeps none.
    #[cfg(test)]
    pub(crate) fn reopen(&mut self, path: PathBuf) {
        if let Some(store) = session::Store::open(path) {
            self.resume(store);
        }
    }

    /// Opens the files of last time from the session `store` holds,
    /// unless the settings say not to, and keeps the session there from
    /// now on.
    pub(crate) fn resume(&mut self, mut store: session::Store) {
        // laid out as last time, whether or not its files are opened again
        if let Some(window) = session::window(store.path()) {
            self.preview.share = window.preview;
            self.keeping.window = Some(window);
        }
        // with the setting off, the first save empties what is there
        if self.config.gui.reopen_files {
            let loaded = match store.read() {
                Ok(loaded) => loaded,
                // not to be written over, then
                Err(err) => return self.say(session_unsaved(store.path(), &err)),
            };
            if let Some(unreadable) = loaded.unreadable {
                let message = Message::info(match unreadable.files {
                    Some(count) => later!("files-unreadable", count = count),
                    None => later!("session-unreadable"),
                });
                self.say(message.file(unreadable.aside).actions(&[Action::ShowInFolder]));
            }
            let restored = loaded.session.restore(store.path(), self.next_id);
            self.next_id += restored.items.len() as u64;
            self.items = restored.items;
            self.outputs.written.extend(restored.written);
            if let Some(id) = restored.selected.or(self.items.last().map(|item| item.id)) {
                self.select(id);
            }
            if restored.gone > 0 {
                self.say(Message::info(later!("files-gone", count = restored.gone)));
            }
        }
        self.keeping.store = Some(store);
    }

    /// Shows `message` under what is said already, unless it is among it:
    /// in the corner over the list where it passes, in the banner where it
    /// stays.
    pub(crate) fn say(&mut self, message: Message) {
        self.banner.say(message);
    }

    /// Copies pasted images that have no copy yet next to the session, so
    /// they can be opened again. Where one can't be copied the session
    /// can't be kept: that is said once, as when writing it fails.
    fn copy_pasted(&mut self) {
        let Some(store) = &mut self.keeping.store else { return };
        if !self.config.gui.reopen_files {
            return;
        }
        for item in self.items.iter_mut().filter(|item| item.pasted_copy.is_none()) {
            let Some(image) = item.paste_dir.as_ref().and(item.inputs.first()) else { continue };
            match store.copy_pasted(item.id, image) {
                Ok(name) => item.pasted_copy = Some(name),
                Err(err) => {
                    let message = session_unsaved(store.path(), &err);
                    self.keeping.store = None;
                    return self.say(message);
                }
            }
        }
    }

    /// Adds the files GUIs started since handed over, as dropped files
    /// are, whatever dialog is open, and brings the window forward for
    /// them.
    fn take_handed(&mut self, ctx: &egui::Context) {
        let handed = self.handover.take(ctx);
        if handed.is_empty() {
            return;
        }
        let raised = handed.iter().all(|handed| handed.raised);
        for handed in handed {
            self.add(handed.files);
        }
        self.handover.come_forward(ctx, raised);
    }

    /// Keeps the open files and their settings, if they changed.
    pub(crate) fn save_session(&mut self) {
        // those pasted while the setting was on have none yet
        self.copy_pasted();
        let Some(store) = &mut self.keeping.store else { return };
        // with the setting off, nothing is kept: an empty session, whose
        // saving removes the copies of pasted images, so they are copied
        // again once it is back on
        let removed = self.removed.iter_mut().flat_map(Removed::items_mut);
        // the copies of those removed a moment ago are kept while they may
        // be put back, as they come back with them
        let (items, held): (&[Item], Vec<String>) = if self.config.gui.reopen_files {
            (&self.items, removed.filter_map(|item| item.pasted_copy.clone()).collect())
        } else {
            self.items.iter_mut().chain(removed).for_each(|item| item.pasted_copy = None);
            (&[], Vec::new())
        };
        let session = session::Session::of(items, self.selected, &self.outputs.written);
        let session = session.with_window(self.keeping.window);
        if let Err(err) = store.save(&session, held) {
            let message = session_unsaved(store.path(), &err);
            // once is enough
            self.keeping.store = None;
            self.say(message);
        }
    }

    pub(crate) fn with(config: Config, config_path: Option<PathBuf>, presets: Presets) -> App {
        App {
            config_path,
            config,
            presets,
            presets_dir: None,
            items: Vec::new(),
            next_id: 0,
            selected: None,
            recent: VecDeque::new(),
            work: Work::default(),
            outputs: Outputs::default(),
            ffmpeg: Ffmpeg::default(),
            preview: Preview::default(),
            picker: Picker::default(),
            dialogs: Dialogs::default(),
            look: theme::Look::default(),
            keeping: session::Keeping::default(),
            handover: instance::Handover::default(),
            fonts: crate::fonts::Fonts::default(),
            banner: Banner::default(),
            removed: None,
            edits: crate::history::Edits::default(),
            settings_reset: None,
            bar: crate::actions::Bar::default(),
            input: crate::keys::Input::default(),
            list: crate::files::List::default(),
            #[cfg(all(unix, not(target_os = "macos")))]
            _toplevel_icon: None,
        }
    }

    /// Keeps UI scale and `config.gui.scale` in sync. The configured scale is
    /// applied on startup and when changed in Settings (which saves on confirm,
    /// like theme changes). Zooming via egui's shortcuts (`Ctrl++`/`Ctrl+=`,
    /// `Ctrl+-`, `Ctrl+0`) saves immediately, like the theme toggle button.
    /// Because egui applies a requested zoom factor on the next frame,
    /// `scale_shown` tracks the last requested or observed value.
    fn follow_scale(&mut self, ctx: &egui::Context) {
        let zoom = ctx.zoom_factor();
        let set = self.config.gui.scale as f32;
        let alike = |a: f32, b: f32| (a - b).abs() < 0.005;
        match self.look.scale_shown {
            // the setting changed, by Settings, or as the GUI starts
            Some(shown) if !alike(set, shown) => self.look.scaling.set(ctx, set),
            None => self.look.scaling.set(ctx, set),
            // what was asked, now applied
            Some(shown) if alike(zoom, shown) => return,
            // by the keys, Settings open or not; or by egui, were it to
            // zoom past the scales the setting has
            Some(_) => {
                let scale = crate::config::within_scales(f64::from(zoom));
                self.save_setting(|gui| gui.scale = scale);
                if !alike(zoom, scale as f32) {
                    self.look.scaling.set(ctx, scale as f32);
                }
                self.look.scale_shown = Some(scale as f32);
                return;
            }
        }
        self.look.scale_shown = Some(set);
    }

    pub(crate) fn style(&self, ctx: &egui::Context) {
        ctx.set_fonts(fonts());
        set_theme(ctx, self.config.gui.theme);
        theme::apply(ctx, self.look.applied_accent);
        ctx.all_styles_mut(|style| {
            use egui::{FontFamily, FontId, TextStyle};
            // headings stand out by their weight more than their size
            style.text_styles = [
                (TextStyle::Heading, FontId::new(widgets::TITLE, crate::fonts::medium())),
                (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
                (TextStyle::Button, FontId::new(14.0, FontFamily::Proportional)),
                (TextStyle::Small, FontId::new(11.5, FontFamily::Proportional)),
                (TextStyle::Monospace, FontId::new(13.0, FontFamily::Monospace)),
            ]
            .into();
        });
    }

    /// Keeps how the window is laid out, for the session: its size and
    /// place while it is neither maximised nor full screen, and the width
    /// of the list, `list`, where it isn't narrowed by a small window.
    fn follow_window(&mut self, ctx: &egui::Context, list: Option<f32>) {
        let zoom = ctx.zoom_factor();
        let (inner, outer, maximized, other) = ctx.input(|input| {
            let viewport = input.viewport();
            let other = viewport.minimized == Some(true) || viewport.fullscreen == Some(true);
            (viewport.inner_rect, viewport.outer_rect, viewport.maximized == Some(true), other)
        });
        let window = self.keeping.window.get_or_insert(session::Window {
            size: [1280.0, 820.0],
            position: None,
            maximized: false,
            list: FILES_WIDTH,
            preview: PREVIEW_SHARE,
        });
        // in the system's points, whole, so it stays the same as the
        // window does
        let whole = |value: egui::Vec2| [(value.x * zoom).round(), (value.y * zoom).round()];
        if !maximized && !other {
            if let Some(inner) = inner {
                window.size = whole(inner.size());
            }
            window.position = outer.map(|outer| whole(outer.min.to_vec2()));
        }
        if !other {
            window.maximized = maximized;
        }
        if let Some(list) = list {
            window.list = list.round();
        }
        window.preview = self.preview.share;
    }

    /// Which ffmpeg to use and where, as the settings and the command line
    /// say: as on the command line, a path beats a choice.
    pub(crate) fn ffmpeg_settings(&self) -> (FfmpegChoice, Option<PathBuf>) {
        self.ffmpeg.settings(&self.config.ffmpeg)
    }

    pub(crate) fn backend(&self) -> Result<Backend, crate::l10n::Text> {
        self.ffmpeg.backend(&self.config.ffmpeg)
    }

    pub(crate) fn item(&self, id: u64) -> Option<&Item> {
        self.items.iter().find(|item| item.id == id)
    }

    pub(crate) fn item_mut(&mut self, id: u64) -> Option<&mut Item> {
        self.items.iter_mut().find(|item| item.id == id)
    }

    pub(crate) fn select(&mut self, id: u64) {
        self.selected = Some(id);
        self.recent.retain(|&other| other != id);
        self.recent.push_front(id);
        // the oldest give their frames back
        while self.recent.len() > FRAMES_HELD {
            let old = self.recent.pop_back().expect("longer than FRAMES_HELD");
            if let Some(item) = self.item_mut(old) {
                release(item);
            }
        }
    }

    /// Adds files: each its own item. Directories are the frames of one
    /// animation.
    pub(crate) fn add(&mut self, paths: Vec<PathBuf>) {
        let mut last = None;
        for path in paths {
            let sequence = path.is_dir();
            last = Some(self.push(Item::new(
                self.next_id,
                vec![path],
                sequence,
                self.config.gui.target.unwrap_or_default(),
            )));
        }
        if let Some(id) = last {
            self.select(id);
        }
    }

    /// Adds images as the frames of one animation.
    pub(crate) fn add_frames(&mut self, files: Vec<PathBuf>) {
        if files.is_empty() {
            return;
        }
        let item = Item::new(self.next_id, files, true, self.config.gui.target.unwrap_or_default());
        let id = self.push(item);
        self.select(id);
    }

    fn push(&mut self, item: Item) -> u64 {
        let id = item.id;
        self.items.push(item);
        self.next_id += 1;
        id
    }

    /// Adds what is on the clipboard: copied files, paths or an image.
    pub(crate) fn paste(&mut self) {
        match tgradish_core::clipboard::paste() {
            Ok(Pasted { files, image_dir: None }) => self.add(files),
            Ok(Pasted { files, image_dir: Some(dir) }) => self.add_pasted(files, dir),
            Err(err) => self.say(not_pasted(&err)),
        }
    }

    /// Adds a pasted image, the one file in `dir`, which is kept as long
    /// as the item is, and copied next to the session at once: `dir` goes
    /// when the GUI closes.
    pub(crate) fn add_pasted(&mut self, files: Vec<PathBuf>, dir: tempfile::TempDir) {
        let mut item =
            Item::new(self.next_id, files, false, self.config.gui.target.unwrap_or_default());
        item.paste_dir = Some(dir);
        let id = self.push(item);
        self.select(id);
        self.copy_pasted();
    }

    /// Takes the file `id` out of the list, which can be undone a while.
    pub(crate) fn remove(&mut self, id: u64) {
        self.remove_all(&[id]);
    }

    /// Takes the files `ids` out of the list, stopping their conversions;
    /// they are kept, with their settings and results, while a notice
    /// offers to put them back, with those removed just before.
    pub(crate) fn remove_all(&mut self, ids: &[u64]) {
        // a number typed in one of them taken first, in the next frame,
        // which shows that file a frame more for it
        if self.edits.typed.is_some_and(|file| ids.contains(&file)) {
            self.edits.removing.extend_from_slice(ids);
            return;
        }
        let selected = self.selected.filter(|id| ids.contains(id));
        let mut taken = Vec::new();
        let mut index = 0;
        while index < self.items.len() {
            if !ids.contains(&self.items[index].id) {
                index += 1;
                continue;
            }
            let mut item = self.items.remove(index);
            if let Some(conversion) = item.job.take() {
                conversion.job.cancel();
            }
            release(&mut item);
            taken.push((index + taken.len(), item));
        }
        if taken.is_empty() {
            return;
        }
        self.work.queue.retain(|id| !ids.contains(id));
        self.recent.retain(|id| !ids.contains(id));
        if selected.is_some() {
            self.selected = self.recent.front().copied().or(self.items.last().map(|item| item.id));
        }
        // with those removed a moment ago, which were put back before these
        let removed = self.removed.get_or_insert_with(Removed::default);
        removed.batches.push(taken);
        removed.selected = removed.selected.or(selected);
        let count = removed.batches.iter().map(Vec::len).sum::<usize>();
        let message = Message::info(later!("files-removed", count = count));
        self.say(message.actions(&[Action::Undo]).about(Subject::Removed));
    }

    /// Puts the files removed a moment ago back where they were, with
    /// their settings and results.
    pub(crate) fn undo_removing(&mut self) {
        let Some(removed) = self.removed.take() else { return };
        self.banner.forget(Subject::Removed);
        // the latest out first back, each where it was among the rest
        for batch in removed.batches.into_iter().rev() {
            for (index, item) in batch {
                let index = index.min(self.items.len());
                self.items.insert(index, item);
            }
        }
        if let Some(id) = removed.selected {
            self.select(id);
        }
    }

    /// Ctrl+Z: puts back the files just removed while a notice offers
    /// to, else undoes the last change to the selected file's settings.
    pub(crate) fn undo(&mut self, ctx: &egui::Context) {
        if self.removed.is_some() {
            return self.undo_removing();
        }
        self.step_history(ctx, true);
    }

    /// Ctrl+Shift+Z: makes the last change undone to the selected file's
    /// settings again.
    pub(crate) fn redo(&mut self, ctx: &egui::Context) {
        self.step_history(ctx, false);
    }

    /// Whether [`App::undo`] has anything to do.
    pub(crate) fn can_undo(&self) -> bool {
        let selected = self.selected.and_then(|id| self.item(id));
        self.removed.is_some() || selected.is_some_and(|item| item.history.can_undo())
    }

    pub(crate) fn can_redo(&self) -> bool {
        let selected = self.selected.and_then(|id| self.item(id));
        selected.is_some_and(|item| item.history.can_redo())
    }

    fn step_history(&mut self, ctx: &egui::Context, back: bool) {
        let Some(item) = self.selected.and_then(|id| self.item_mut(id)) else { return };
        // not halfway through an edit held by the pointer, as a drag, whose
        // next frame would make again what was undone; one under way only
        // as a number field has the focus is committed first, as a screen
        // reader's Undo leaves it focused
        let held = ctx.input(|input| input.pointer.any_down());
        if item.history.editing() && held {
            return;
        }
        if crate::history::step(item, back) {
            ctx.request_repaint();
        }
    }

    /// Makes what the user changed of each file's settings so far a step,
    /// before the GUI changes them by itself, as a dialog changes
    /// presets: such a change is no step of theirs, but what the settings
    /// are from then on, which [`App::take_in_edits`] takes in after it.
    pub(crate) fn settle_edits(&mut self) {
        self.items.iter_mut().for_each(crate::history::flush);
    }

    pub(crate) fn take_in_edits(&mut self) {
        self.items.iter_mut().for_each(crate::history::take_in);
    }

    /// Takes in the changes to files' settings this frame made, with what
    /// their controls said of their edits; another frame is drawn after
    /// one, for what the GUI makes of it.
    fn follow_edits(&mut self, ctx: &egui::Context) {
        let frame = self.edits.frames.end(ctx, self.edits.drawn);
        let selected = self.edits.drawn;
        // what the settings drawn make of the crop, as an integer scale
        // holds it, as part of the change that brought it about in this
        // frame, wherever that was drawn
        if let Some(item) = self.items.iter_mut().find(|item| Some(item.id) == selected) {
            crate::file_settings::keep_crop(item, &self.presets, &self.config);
        }
        // only the file whose settings were drawn is changed by hand
        let other = crate::history::Frame { input: false, ..frame };
        let items = self.items.iter_mut().map(|item| match Some(item.id) == selected {
            true => (item, frame),
            false => (item, other),
        });
        if crate::history::follow(ctx, items) {
            ctx.request_repaint();
        }
    }

    /// Puts every setting of the Settings dialog back to its default, with
    /// a message that offers to undo it. Settings, which is open, keeps
    /// them as it keeps any change.
    pub(crate) fn reset_settings(&mut self) {
        let before = self.config.clone();
        self.take_dialog_settings(&Config::default());
        self.dialogs.settings.forget_typed();
        self.settings_reset = Some(before);
        let message = Message::info(later!("settings-reset"));
        self.say(message.actions(&[Action::UndoReset]).about(Subject::SettingsReset));
    }

    /// Puts back the settings as they were before they were reset, and
    /// keeps them, at once where Settings is closed by now.
    pub(crate) fn undo_reset(&mut self) {
        let Some(before) = self.settings_reset.take() else { return };
        self.banner.forget(Subject::SettingsReset);
        self.take_dialog_settings(&before);
        self.dialogs.settings.forget_typed();
        if !self.dialogs.settings.is_open() {
            self.save_config_setting(|config| dialog_settings(&before, config));
        }
    }

    /// Takes the settings the Settings dialog shows from `from`: the
    /// default presets as Settings picks them, so the files that follow
    /// them may fit another way, and the GUI's language as it changes.
    fn take_dialog_settings(&mut self, from: &Config) {
        use tgradish_core::presets::Format;
        for format in [Format::Webm, Format::Tgs] {
            let name = from.preset_for(format).to_owned();
            if name != self.config.preset_for(format) {
                self.set_default_preset(format, name);
            }
        }
        let language = self.config.gui.language.clone();
        dialog_settings(from, &mut self.config);
        if self.config.gui.language != language {
            crate::l10n::choose(self.config.gui.language.as_deref());
        }
    }

    /// Lets go of files removed once the offer to put them back is gone.
    pub(crate) fn forget_removed(&mut self) {
        let offered =
            self.banner.rows.iter().any(|said| said.message.subject == Some(Subject::Removed));
        if !offered {
            self.removed = None;
        }
    }

    /// Queues the item for converting with its settings as they are now.
    pub(crate) fn enqueue(&mut self, id: u64) {
        // not while something keeps it from being converted as it is
        let Some(item) = self.item(id).filter(|item| !item.blocked()) else { return };
        // as things are now, not as they were when the frame started, nor
        // as files were seen a moment ago
        self.outputs.probes.forget();
        let output = self.work_out_output(item);
        // counted from the first while nothing else converts
        if self.items.iter().all(|item| item.job.is_none()) {
            self.work.batch = 0;
        }
        let item = self.item_mut(id).expect("found above");
        let again = item.job.as_ref().inspect(|conversion| conversion.job.cancel()).is_some();
        item.job = Some(Conversion::of(Job::waiting(output), item.format, item.choices.clone()));
        if !again {
            self.work.batch += 1;
        }
        self.work.queue.retain(|&other| other != id);
        self.work.queue.push_back(id);
    }

    /// Stops every conversion, and takes what waits out of the queue.
    pub(crate) fn stop_all(&mut self) {
        for item in &mut self.items {
            let Some(conversion) = &item.job else { continue };
            conversion.job.cancel();
            // waiting, it is as if never asked for; running, it stops and
            // says so
            if conversion.job.is_waiting() {
                item.job = None;
            }
        }
        self.work.queue.clear();
    }

    /// Changes a setting of the GUI, and keeps that change in the config
    /// file at once, without the rest of what Settings changed.
    pub(crate) fn save_setting(&mut self, change: impl Fn(&mut crate::config::GuiConfig)) {
        self.save_config_setting(|config| change(&mut config.gui));
    }

    /// [`App::save_setting`] for any of the settings.
    pub(crate) fn save_config_setting(&mut self, change: impl Fn(&mut Config)) {
        change(&mut self.config);
        self.config.forget_overridden();
        let Some(path) = &self.config_path else { return };
        let saved = Config::load(path).and_then(|mut saved| {
            change(&mut saved);
            saved.save(path)
        });
        match saved {
            // whatever was said of the file is past
            Ok(()) => self.banner.forget(Subject::SettingsFile),
            Err(err @ tgradish_core::Error::Config { .. }) => {
                self.say(settings_unreadable(later!("setting-unsaved", "unreadable"), &err));
            }
            Err(err) => self.say(told(Message::warning(later!("setting-unsaved")), &err)),
        }
    }

    /// Whether a dialog is open over the rest.
    pub(crate) fn dialog_open(&self) -> bool {
        self.picker.is_open() || self.dialogs.is_open()
    }
}

/// The GUI's own dialogs over the rest, each open or not, with what is
/// typed in them: the system's file dialogs are the [`Picker`]'s.
#[derive(Default)]
pub(crate) struct Dialogs {
    pub(crate) settings: settings_dialog::SettingsDialog,
    /// A dialog of the user's presets, open over the rest.
    pub(crate) presets: Option<preset_dialogs::Dialog>,
    pub(crate) inspection: Option<inspect::Inspection>,
    /// Whether the dialog of tgradish's version and licences is open.
    pub(crate) about: bool,
    /// How many times About was closed, which it starts afresh by: how
    /// far it is scrolled and which licences are open are forgotten.
    pub(crate) about_visit: u64,
    /// Whether the dialog that lists the keyboard's shortcuts is open.
    pub(crate) shortcuts: bool,
}

impl Dialogs {
    /// Whether one of them is open.
    pub(crate) fn is_open(&self) -> bool {
        self.settings.is_open()
            || self.about
            || self.shortcuts
            || self.inspection.is_some()
            || self.presets.is_some()
    }

    /// The dialog of tgradish's version and licences, while it is open.
    fn about_dialog(&mut self, ctx: &egui::Context) {
        if !self.about {
            return;
        }
        let modal = widgets::dialog(ctx, "about").width(crate::about::WIDTH).show(ctx, |ui| {
            let crossed = widgets::dialog_title(ui, widgets::title_text(ui, fl!("about-title")));
            // afresh each time it opens
            ui.push_id(self.about_visit, about);
            let closed = widgets::dialog_buttons(ui, |ui| {
                ui.add(widgets::dialog_button(fl!("close"))).clicked()
            });
            crossed || closed
        });
        if modal.inner || modal.should_close() {
            self.about = false;
            self.about_visit += 1;
        }
    }
}

/// Files taken out of the list, each batch as it was removed, with where
/// each was, kept while they may be put back.
#[derive(Default)]
pub(crate) struct Removed {
    batches: Vec<Vec<(usize, Item)>>,
    /// The file selected, if it was removed.
    selected: Option<u64>,
}

impl Removed {
    pub(crate) fn items_mut(&mut self) -> impl Iterator<Item = &mut Item> {
        self.batches.iter_mut().flatten().map(|(_, item)| item)
    }
}

/// Copies the settings the Settings dialog shows from `from` to `to`.
fn dialog_settings(from: &Config, to: &mut Config) {
    (to.ffmpeg.choice, to.ffmpeg.path) = (from.ffmpeg.choice, from.ffmpeg.path.clone());
    to.threads = from.threads;
    (to.preset, to.tgs_preset) = (from.preset.clone(), from.tgs_preset.clone());
    let (gui, from) = (&mut to.gui, &from.gui);
    (gui.output_dir, gui.overwrite, gui.target) =
        (from.output_dir.clone(), from.overwrite, from.target);
    // held back, the choice of language isn't shown
    if crate::l10n::translations_offered() {
        gui.language = from.language.clone();
    }
    (gui.theme, gui.accent) = (from.theme, from.accent);
    (gui.scale, gui.reopen_files, gui.motion) = (from.scale, from.reopen_files, from.motion);
}

/// The settings at `path`, or the defaults where they can't be read, with
/// why. Such a file is copied aside at once, while it is as it was.
fn load_config(path: &Path) -> (Config, Option<tgradish_core::Error>) {
    match Config::load(path) {
        Ok(config) => (config, None),
        Err(err) => {
            // whether it could be is told when it is written over
            let _ = keep_aside(path);
            (Config::default(), Some(err))
        }
    }
}

/// What to say of the settings file that can't be read, as `err` says,
/// `headline` first. Where it isn't settings, as when it was changed by
/// hand or by another version, it can be replaced; read again, once it is
/// put right; and found, by those who would put it right.
pub(crate) fn settings_unreadable(headline: Text, err: &tgradish_core::Error) -> Message {
    let mut message = told(Message::warning(headline), err).about(Subject::SettingsFile);
    message.file = message.file.map(|file| std::path::absolute(&file).unwrap_or(file));
    match err {
        tgradish_core::Error::Config { .. } => {
            message.note(later!("settings-file-note")).actions(&[
                Action::FreshSettings,
                Action::ReadSettingsAgain,
                Action::CopyPath,
                Action::ShowInFolder,
            ])
        }
        _ => message.actions(&[Action::ReadSettingsAgain, Action::CopyPath, Action::ShowInFolder]),
    }
}

/// `message` with what `err` says: the file it is about, where it names
/// one; why, in the GUI's words; and what a program or the system said,
/// as it said it, as what is wrong in a settings file.
pub(crate) fn told(message: Message, err: &tgradish_core::Error) -> Message {
    use tgradish_core::Error;
    match err {
        Error::Config { path, message: said } | Error::Unreadable { path, message: said } => {
            message.file(path).literal(said)
        }
        Error::Io { path, error, .. } => message.file(path).literal(error.to_string()),
        Error::Ffmpeg { program, status, stderr } => {
            let program = program.to_string();
            let failed = later!("program-failed", program = program, status = status.as_str());
            message.reason(failed).literal(stderr)
        }
        err => message.reason(failure(err)),
    }
}

/// What to say of the open files that couldn't be kept at `path` for
/// next time, as the system said why.
pub(crate) fn session_unsaved(path: &Path, err: &std::io::Error) -> Message {
    Message::warning(later!("session-unsaved")).file(path).literal(err.to_string())
}

/// What to say when nothing was pasted, as `err` says why: the clipboard
/// held nothing to add, or it, or the image on it, couldn't be read.
pub(crate) fn not_pasted(err: &tgradish_core::Error) -> Message {
    use tgradish_core::{ClipboardError, Error};
    match err {
        Error::Clipboard(ClipboardError::Empty) => {
            Message::warning(later!("nothing-to-paste")).reason(later!("nothing-to-paste", "why"))
        }
        Error::Clipboard(ClipboardError::Unreadable(said)) => {
            Message::warning(later!("paste-failed")).literal(said)
        }
        Error::Clipboard(ClipboardError::ImageUnsaved(said)) => {
            Message::warning(later!("paste-failed", "image")).literal(said)
        }
        // making the image's file
        err => told(Message::warning(later!("paste-failed", "image")), err),
    }
}

/// Copies an unreadable config file at `path` to `config.toml.unreadable`
/// beside it before overwriting, and returns the backup path. Existing backups
/// with different contents are never overwritten; instead this uses
/// `config.toml.unreadable-2`, `-3`, etc., unless an existing backup already
/// has identical bytes.
pub(crate) fn keep_aside(path: &Path) -> tgradish_core::Result<PathBuf> {
    use std::io::{ErrorKind, Write};
    use tgradish_core::{Error, FileAction};
    let failed = |action: FileAction, path: &Path| {
        let path = path.to_path_buf();
        move |error| Error::Io { action, path, error }
    };
    let bytes = std::fs::read(path).map_err(failed(FileAction::Read, path))?;
    for number in 1..=999 {
        let extension = match number {
            1 => "toml.unreadable".to_owned(),
            _ => format!("toml.unreadable-{number}"),
        };
        let aside = path.with_extension(extension);
        match std::fs::read(&aside) {
            Ok(kept) if kept == bytes => return Ok(aside),
            Ok(_) => continue,
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(failed(FileAction::Read, &aside)(err)),
        }
        // not even a copy another instance made meanwhile is written over
        match std::fs::File::create_new(&aside) {
            Ok(mut file) => {
                file.write_all(&bytes).map_err(failed(FileAction::Write, &aside))?;
                return Ok(aside);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(failed(FileAction::Create, &aside)(err)),
        }
    }
    let many = std::io::Error::other("too many copies of unreadable settings are kept");
    Err(failed(FileAction::Create, &path.with_extension("toml.unreadable"))(many))
}

/// How long the GUI waits as it closes for conversions to stop, so they take
/// their temporary files and ffmpeg's processes with them.
const STOPPING: std::time::Duration = std::time::Duration::from_secs(3);

impl App {
    /// Stops every conversion, and waits a little for them to clean up.
    fn stop_converting(&mut self) {
        let jobs = || self.items.iter().filter_map(|item| item.job.as_ref().map(|c| &c.job));
        jobs().for_each(Job::cancel);
        let deadline = std::time::Instant::now() + STOPPING;
        for item in &mut self.items {
            if let Some(conversion) = &mut item.job {
                conversion.job.wait_until(deadline);
            }
        }
    }
}

/// Makes the GUI light or dark.
pub(crate) fn set_theme(ctx: &egui::Context, theme: crate::config::Theme) {
    use crate::config::Theme;
    ctx.set_theme(match theme {
        Theme::System => egui::ThemePreference::System,
        Theme::Light => egui::ThemePreference::Light,
        Theme::Dark => egui::ThemePreference::Dark,
    });
}

impl eframe::App for App {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // the window is let go of next
        if let Some(instance) = &self.handover.listener {
            instance.detach();
        }
        self.save_session();
        self.stop_converting();
        // the listener shares winit's Wayland connection, which closes next
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(drops) = &mut self.input.drops {
            drops.stop();
        }
    }

    // before every frame, and while the window is minimised and draws none
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.take_handed(ctx);
    }

    /// Says the frame's input at the scale egui applies to it, with the
    /// pointer where it is on the screen as the scale changes.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.look.scaling.follow(ctx, raw_input);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.look.scaling.begun();
        // file dialogs stay over the window, which they are modal for
        self.picker.file_dialog = rfd::FileDialog::new().set_parent(frame);
        self.take_picked();
        self.outputs.this_frame.borrow_mut().clear();
        // converting, or done this frame
        let working = self.items.iter().any(|item| item.job.is_some());
        self.outputs.probes.follow(&ctx, working);
        self.look.follow_accent(&ctx, self.config.gui.accent.colour());
        let motion = self.config.gui.motion && !self.look.less_motion();
        crate::motion::set(&ctx, motion);
        if !motion {
            direct_scrolling(&ctx);
        }
        // a number being typed is taken as the window closes, as its field
        // is drawn this last frame, so that it is saved with the rest
        if ctx.input(|input| input.viewport().close_requested()) {
            widgets::commit_draft(&ctx);
        }
        self.edits.typed = widgets::draft_file(&ctx);
        if let Some(removing) = self.edits.no_longer_waiting() {
            self.remove_all(&removing);
        }
        self.take_input(&ctx);
        self.pump(&ctx);
        self.find_fonts(&ctx);
        // as wide as half the window, leaving the rest the room it needs
        let window = ctx.content_rect().width();
        let widest = (window * 0.5).min(window - crate::preview::NARROWEST_MAIN).max(260.0);
        // apart from the width it has in a small window, or that would stay
        // once the window grows again
        let small = widest < FILES_WIDTH;
        let id = if small { "files-small" } else { "files" };
        // as wide as last time
        let width = match self.keeping.window {
            Some(window) if !small => window.list,
            _ => FILES_WIDTH,
        };
        // without files, the GUI is where they are dropped, until one is
        // added; the list is then as wide as it was
        if self.items.is_empty() {
            self.follow_window(&ctx, None);
            let frame = egui::Frame::side_top_panel(&ctx.global_style());
            let width = egui::PanelState::load(&ctx, egui::Id::new(id))
                .map_or(width, |state| state.size().x)
                .clamp(NARROWEST_LIST, widest)
                - frame.inner_margin.sum().x;
            // its icon where the list's is
            egui::CentralPanel::default().frame(frame).show(ui, |ui| self.welcome(ui, width));
        } else {
            let list = egui::Panel::left(id)
                .resizable(true)
                .default_size(width)
                .size_range(NARROWEST_LIST..=widest)
                .show(ui, |ui| {
                    self.files_panel(ui);
                });
            self.follow_window(&ctx, (!small).then(|| list.response.rect.width()));
            egui::CentralPanel::default().show(ui, |ui| self.main_panel(ui));
        }
        let ffmpeg_given = self.ffmpeg.given != (None, None);
        settings_dialog::show(
            &ctx,
            &mut self.dialogs.settings,
            &mut self.config,
            ffmpeg_given,
            self.config_path.as_deref(),
            &self.presets,
        );
        if let Some(pick) = self.dialogs.settings.pick.take() {
            self.picker.pick(&ctx, pick);
        }
        if std::mem::take(&mut self.dialogs.settings.reset) {
            self.reset_settings();
        }
        if std::mem::take(&mut self.dialogs.settings.wrote) {
            self.banner.forget(Subject::SettingsFile);
        }
        if let Some((format, name)) = self.dialogs.settings.default_preset.take() {
            self.set_default_preset(format, name);
        }
        // as Settings changes them, without saving
        self.config.forget_overridden();
        // as Settings or the theme button changes it
        if self.look.theme_shown != Some(self.config.gui.theme) {
            set_theme(&ctx, self.config.gui.theme);
            self.look.theme_shown = Some(self.config.gui.theme);
        }
        self.follow_scale(&ctx);
        self.inspection_dialog(&ctx);
        self.dialogs.shortcuts_dialog(&ctx);
        self.preset_dialogs(&ctx);
        self.dialogs.about_dialog(&ctx);
        for (message, action) in self.banner.show(&ctx) {
            self.act(&ctx, &message, action);
        }
        self.forget_removed();
        if !self.banner.rows.iter().any(|said| said.message.subject == Some(Subject::SettingsReset))
        {
            self.settings_reset = None;
        }
        if let Some(action) = crate::banner::asked(&ctx) {
            self.act(&ctx, &Message::info(""), action);
        }
        theme::focus_ring(&ctx);
        // files dropped are shown where they go: on the list, or the drop
        // zone without one, never over the preview
        self.input.end_hovering();
        // links clicked, opened as files are shown in their folder: eframe
        // opens them only with a dependency much larger than this
        let mut links = Vec::new();
        ctx.output_mut(|output| {
            output.commands.retain(|command| match command {
                egui::OutputCommand::OpenUrl(open) => {
                    links.push(open.url.clone());
                    false
                }
                _ => true,
            })
        });
        links.iter().for_each(|url| system::browse(url));
        self.follow_edits(&ctx);
        // last, as egui would take them
        self.look.scaling.keys(&ctx);
        // every few seconds, so a crash loses little; what changed is kept
        // even if nothing is drawn again before then
        let now = ctx.input(|input| input.time);
        if now >= self.keeping.next_save {
            self.keeping.next_save = now + 2.0;
            self.save_session();
        } else if self.keeping.store.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(
                self.keeping.next_save - now,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use egui_kittest::kittest::Queryable;
    use tgradish_core::presets::Format;
    use tgradish_core::telegram;

    use super::*;
    use crate::testing::{convert, finish, harness, has_ffmpeg, pasted_image, square};

    #[test]
    fn copies_pasted_images_as_they_are_pasted() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state").join("session.json");
        let copies = dir.path().join("state").join("pasted");
        let mut harness = harness(Config::default());
        harness.state_mut().reopen(state.clone());
        let (files, folder) = pasted_image();
        harness.state_mut().add_pasted(files, folder);
        // there before the session is next written
        assert_eq!(std::fs::read_dir(&copies).unwrap().count(), 1);
        assert!(harness.state().items[0].pasted_copy.is_some() && !state.exists());

        // where copies can't be made, that is said once and not tried again
        std::fs::remove_dir_all(&copies).unwrap();
        std::fs::write(&copies, b"in the way").unwrap();
        for _ in 0..2 {
            let (files, folder) = pasted_image();
            harness.state_mut().add_pasted(files, folder);
            let app = harness.state_mut();
            let said = crate::testing::said(app).contains("kept for next time");
            app.banner.rows.clear();
            assert_eq!(said, app.items.len() == 2);
            assert!(app.keeping.store.is_none() && app.items.last().unwrap().pasted_copy.is_none());
        }
        harness.state_mut().save_session();
        assert_eq!(std::fs::read(&copies).unwrap(), b"in the way");
    }

    #[test]
    fn copies_pasted_images_again_once_the_files_are_kept_again() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state").join("session.json");
        let mut first = harness(Config::default());
        first.state_mut().reopen(state.clone());
        let (files, folder) = pasted_image();
        first.state_mut().add_pasted(files, folder);
        first.state_mut().save_session();
        // turned off, and on again before the GUI closes
        first.state_mut().config.gui.reopen_files = false;
        first.state_mut().save_session();
        first.state_mut().config.gui.reopen_files = true;
        first.state_mut().save_session();
        drop(first);

        let mut second = harness(Config::default());
        second.state_mut().reopen(state);
        assert_eq!(second.state().items.len(), 1);
        assert!(second.state().banner.rows.is_empty(), "{}", crate::testing::said(second.state()));
    }

    #[test]
    fn keeps_the_copy_of_a_pasted_image_while_it_may_be_put_back() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state").join("session.json");
        let copies = state.with_file_name("pasted");
        let mut first = harness(Config::default());
        first.state_mut().reopen(state.clone());
        let (files, folder) = pasted_image();
        first.state_mut().add_pasted(files, folder);
        first.state_mut().save_session();
        let id = first.state().items[0].id;
        first.state_mut().remove(id);
        first.state_mut().save_session();
        assert_eq!(std::fs::read_dir(&copies).unwrap().count(), 1);
        first.state_mut().undo_removing();
        first.state_mut().save_session();
        drop(first);

        let mut second = harness(Config::default());
        second.state_mut().reopen(state.clone());
        assert_eq!(second.state().items.len(), 1);
        assert!(second.state().banner.rows.is_empty(), "{}", crate::testing::said(second.state()));

        // and lets go of it once it can't be
        let id = second.state().items[0].id;
        second.state_mut().remove(id);
        second.state_mut().save_session();
        assert_eq!(std::fs::read_dir(&copies).unwrap().count(), 1);
        second.state_mut().banner.rows.clear();
        second.state_mut().forget_removed();
        second.state_mut().save_session();
        assert_eq!(std::fs::read_dir(&copies).unwrap().count(), 0);
    }

    #[test]
    fn leaves_the_session_to_the_instance_that_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state").join("session.json");
        let mut first = harness(Config::default());
        first.state_mut().reopen(state.clone());
        let (files, folder) = pasted_image();
        first.state_mut().add_pasted(files, folder);
        first.state_mut().save_session();
        let written = std::fs::read_to_string(&state).unwrap();

        // a second instance meanwhile, whose own files are kept nowhere
        let mut second = harness(Config::default());
        second.state_mut().reopen(state.clone());
        assert!(second.state().keeping.store.is_none() && second.state().items.is_empty());
        let art = dir.path().join("art.png");
        square(&art, [255, 0, 0, 255]);
        second.state_mut().add(vec![art]);
        second.state_mut().save_session();
        assert!(second.state().banner.rows.is_empty());
        assert_eq!(std::fs::read_to_string(&state).unwrap(), written);
        assert_eq!(std::fs::read_dir(state.with_file_name("pasted")).unwrap().count(), 1);

        // the next one, once the first has closed, has its files
        drop(first);
        let mut third = harness(Config::default());
        third.state_mut().reopen(state);
        assert_eq!(third.state().items.len(), 1);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn adds_the_files_a_gui_started_later_hands_over_as_dropped_ones() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state").join("session.json");
        let instance::Start::First { store, listener: Some(listener) } =
            instance::start(state.clone(), &instance::Request::default())
        else {
            panic!("not the first, listening");
        };
        let mut first = harness(Config::default());
        listener.attach(&first.ctx);
        first.state_mut().resume(store);
        first.state_mut().handover.listener = Some(listener);
        // behind a dialog, as a drop is
        first.state_mut().dialogs.about = true;
        first.run_steps(2);

        let art = dir.path().join("art.png");
        square(&art, [255, 0, 0, 255]);
        let frames = dir.path().join("frames");
        std::fs::create_dir(&frames).unwrap();
        square(&frames.join("1.png"), [0, 0, 255, 255]);
        let request =
            instance::Request { files: vec![art.clone(), frames.clone()], ..Default::default() };
        assert!(matches!(instance::start(state, &request), instance::Start::HandedOver));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while first.state().items.is_empty() && std::time::Instant::now() < deadline {
            first.step();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let app = first.state();
        let added: Vec<_> =
            app.items.iter().map(|item| (item.inputs.clone(), item.sequence)).collect();
        assert_eq!(added, [(vec![art], false), (vec![frames], true)]);
        assert_eq!(app.selected, Some(app.items[1].id));
        assert!(app.dialogs.about);
    }

    #[test]
    fn makes_a_pasted_image_again_where_it_made_it_last_time() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state").join("session.json");
        let mut config = Config::default();
        config.gui.output_dir = Some(dir.path().join("out"));
        let output = dir.path().join("out").join("clipboard.sticker.tgs");
        let mut first = harness(config.clone());
        first.state_mut().reopen(state.clone());
        let (files, folder) = pasted_image();
        first.state_mut().add_pasted(files, folder);
        finish(&mut first);
        convert(&first);
        first.run_steps(2);
        finish(&mut first);
        assert_eq!(crate::testing::made_job(&first.state().items[0]).output, output);
        first.state_mut().save_session();
        drop(first);

        // the next run names the result the same, and knows the file
        // there for the image's own
        let mut second = harness(config);
        second.state_mut().reopen(state);
        finish(&mut second);
        let app = second.state();
        assert_eq!(app.work_out_output(&app.items[0]), output);
        second.state_mut().items[0].choices.tgs.keep_canvas = Some(true);
        second.run_steps(2);
        convert(&second);
        second.run_steps(2);
        finish(&mut second);
        assert_eq!(crate::testing::made_job(&second.state().items[0]).output, output);
        assert_eq!(std::fs::read_dir(dir.path().join("out")).unwrap().count(), 1);
    }

    #[test]
    fn shows_a_result_of_last_time_as_it_was_made() {
        if !has_ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let art = dir.path().join("art.png");
        square(&art, [255, 0, 0, 255]);
        let state = dir.path().join("state").join("session.json");
        let mut config = Config::default();
        config.gui.output_dir = Some(dir.path().join("out"));
        let mut first = harness(config.clone());
        first.state_mut().reopen(state.clone());
        first.state_mut().add(vec![art]);
        finish(&mut first);
        {
            let item = &mut first.state_mut().items[0];
            (item.format, item.format_guessed) = (Format::Webp, false);
            item.choices.target = telegram::Target::Emoji;
        }
        first.run_steps(2);
        convert(&first);
        first.run_steps(2);
        finish(&mut first);
        first.state_mut().save_session();
        drop(first);

        let mut second = harness(config);
        second.state_mut().reopen(state);
        finish(&mut second);
        let item = &second.state().items[0];
        assert!(item.result_is_current());
        assert_eq!(item.made.as_ref().map(|made| made.format), Some(Format::Webp));
        // checked as an emoji, which a sticker's size isn't
        let Some(crate::jobs::Status::Done(done)) = item.made.as_ref().map(|made| &made.job.status)
        else {
            panic!("not made");
        };
        assert!(done.problems.is_empty(), "{:?}", done.problems);
        second.get_by_label_contains(&fl!("telegram-accepts"));
        // and shown
        assert!(item.result_clip.ready().is_some() && item.result_thumb.is_some());
    }

    #[test]
    fn shows_a_tgs_result_of_last_time_as_it_was_made() {
        use crate::jobs::Status;
        let dir = tempfile::tempdir().unwrap();
        let art = crate::testing::corpus(dir.path(), "walker_2x.gif", "walker.gif");
        let state = dir.path().join("state").join("session.json");
        let mut config = Config::default();
        config.gui.output_dir = Some(dir.path().join("out"));
        let mut first = harness(config.clone());
        first.state_mut().reopen(state.clone());
        first.state_mut().add(vec![art]);
        finish(&mut first);
        let id = first.state().items[0].id;
        first.state_mut().select(id);
        assert_eq!(first.state().items[0].format, Format::Tgs);
        convert(&first);
        first.run_steps(2);
        finish(&mut first);
        let shown = |item: &Item| {
            let clip = item.result_clip.ready()?;
            Some((clip.width, clip.height, clip.frames.clone(), clip.times.clone()))
        };
        let item = &first.state().items[0];
        let fresh = shown(item).expect("drawn as it was made");
        let output = crate::testing::made_job(item).output.clone();
        // its frames are kept once, where they show, and its art no more
        let Some(Status::Done(done)) = item.made.as_ref().map(|made| &made.job.status) else {
            panic!("not made");
        };
        assert!(done.drawing.is_none());
        // let go of, as when other files are looked at, and read again
        crate::work::release(&mut first.state_mut().items[0]);
        finish(&mut first);
        assert_eq!(shown(&first.state().items[0]).as_ref(), Some(&fresh));
        // and taken out of the list and put back
        first.state_mut().remove(id);
        first.state_mut().undo_removing();
        finish(&mut first);
        assert_eq!(shown(&first.state().items[0]).as_ref(), Some(&fresh));
        first.state_mut().save_session();
        drop(first);

        // and the next time the GUI starts, drawn from the file
        let mut second = harness(config);
        second.state_mut().reopen(state);
        finish(&mut second);
        let item = &second.state().items[0];
        assert!(item.result_is_current() && item.result_thumb.is_some());
        assert_eq!(shown(item), Some(fresh));
        // replaced by a sticker tgradish can't draw, a circle, which it says
        let circle = concat!(
            r#"{"v":"5.7.2","fr":60,"ip":0,"op":60,"w":512,"h":512,"layers":[{"ty":4,"ks":{},"#,
            r#""ip":0,"op":60,"shapes":[{"ty":"gr","it":[{"ty":"el","p":{"k":[256,256]},"#,
            r#""s":{"k":[200,200]}},{"ty":"fl","c":{"k":[1,0,0]}},{"ty":"tr"}]}]}]}"#,
        );
        std::fs::write(&output, circle).unwrap();
        let id = second.state().items[0].id;
        second.state_mut().select(id);
        crate::work::release(&mut second.state_mut().items[0]);
        finish(&mut second);
        let item = &second.state().items[0];
        let unseen = fl!("tgs-unseen");
        assert!(matches!(&item.result_clip, crate::media::Load::Failed(why) if *why == unseen));
    }

    #[test]
    fn stops_converting_on_exit() {
        let dir = tempfile::tempdir().unwrap();
        let Some(video) = crate::testing::video_of(dir.path(), "1280x720", 8) else { return };
        let mut config = Config::default();
        config.ffmpeg.choice = FfmpegChoice::System;
        config.gui.output_dir = Some(dir.path().join("out"));
        let mut harness = harness(config);
        harness.state_mut().add(vec![video]);
        finish(&mut harness);
        convert(&harness);
        harness.run_steps(2);
        let running = |app: &App| app.items[0].job.as_ref().is_some_and(|c| c.job.is_running());
        assert!(running(harness.state()));
        eframe::App::on_exit(harness.state_mut(), None);
        // its worker is done, having said it stopped
        let job = &mut harness.state_mut().items[0].job.as_mut().unwrap().job;
        assert!(job.wait_until(std::time::Instant::now()));
        job.poll();
        assert!(matches!(job.status, crate::jobs::Status::Cancelled), "{:?}", job.status);
    }

    #[test]
    fn saves_no_ffmpeg_the_command_line_chose() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut app = App::with(Config::default(), Some(path.clone()), Presets::builtin());
        app.ffmpeg.given = (None, Some(dir.path().join("no-ffmpeg-here")));
        // used, though nothing is found there
        assert!(app.backend().is_err());
        app.save_setting(|gui| gui.overwrite = true);
        app.config.save(&path).unwrap();
        let saved = Config::load(&path).unwrap();
        assert!(saved.gui.overwrite && saved.ffmpeg == Config::default().ffmpeg);
    }

    #[test]
    fn keeps_settings_it_cannot_read_before_they_are_saved_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "made-up = 1\n").unwrap();
        let (config, unreadable) = load_config(&path);
        assert!(unreadable.is_some());
        assert_eq!(config, Config::default());
        let kept = dir.path().join("config.toml.unreadable");
        assert_eq!(std::fs::read_to_string(kept).unwrap(), "made-up = 1\n");
        // a file that is fine is left alone
        std::fs::write(&path, "").unwrap();
        assert!(load_config(&path).1.is_none());
    }

    #[test]
    fn never_writes_over_a_copy_of_settings_kept_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let aside = |name: &str| dir.path().join(name);
        std::fs::write(&path, "first = 1\n").unwrap();
        assert_eq!(keep_aside(&path).unwrap(), aside("config.toml.unreadable"));
        // the same again is kept once; something else beside it
        assert_eq!(keep_aside(&path).unwrap(), aside("config.toml.unreadable"));
        std::fs::write(&path, "second = 2\n").unwrap();
        assert_eq!(keep_aside(&path).unwrap(), aside("config.toml.unreadable-2"));
        let read = |name: &str| std::fs::read_to_string(aside(name)).unwrap();
        assert_eq!(read("config.toml.unreadable"), "first = 1\n");
        assert_eq!(read("config.toml.unreadable-2"), "second = 2\n");
    }

    #[cfg(unix)]
    #[test]
    fn says_everything_it_cannot_read_as_it_opens() {
        let dir = tempfile::tempdir().unwrap();
        let Some(presets) = crate::testing::unlistable(dir.path()) else { return };
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "made-up = 1\n").unwrap();
        let mut app = App::with(Config::default(), Some(path.clone()), Presets::builtin());
        app.start(load_config(&path).1, Some(presets.clone()));
        let said = crate::testing::said(&app);
        for saying in ["settings file can't be read", "config.toml", "presets couldn't"] {
            assert!(said.contains(saying), "{saying} in {said}");
        }
        crate::testing::listable(&presets);
    }

    #[test]
    fn says_the_session_is_unsaved_under_what_it_said_before() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let mut app = App::with(Config::default(), None, Presets::builtin());
        app.reopen(state.join("session.json"));
        // a folder in the session's place, so saving it fails; not a file
        // in place of its folder, which can't be removed everywhere while
        // the session's lock in it is open
        std::fs::create_dir(state.join("session.json")).unwrap();
        app.say(Message::info("Something said before"));
        let art = dir.path().join("art.png");
        square(&art, [255, 0, 0, 255]);
        app.add(vec![art]);
        app.save_session();
        let said = crate::testing::said(&app);
        assert!(said.starts_with("Something said before\n"), "{said}");
        assert!(said.contains("kept for next time"), "{said}");
    }

    #[test]
    fn keeps_a_session_it_cannot_read_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("session.json");
        let aside = dir.path().join("session.json.unreadable");
        std::fs::write(&state, r#"{"version":99,"items":[{"of":"a later tgradish"}]}"#).unwrap();
        let mut harness = harness(Config::default());
        harness.state_mut().reopen(state.clone());
        harness.run_steps(2);
        harness.get_by_label(&fl!("session-unreadable"));
        // written anew by this run, the other kept beside it
        harness.state_mut().save_session();
        assert!(std::fs::read_to_string(&aside).unwrap().contains("a later tgradish"));
        assert!(std::fs::read_to_string(&state).unwrap().contains(r#""version":1"#));

        // told to forget the files, the next run reads none and keeps none
        drop(harness);
        std::fs::write(&state, "anything").unwrap();
        let mut config = Config::default();
        config.gui.reopen_files = false;
        let mut harness = self::harness(config);
        harness.state_mut().reopen(state.clone());
        harness.state_mut().save_session();
        assert!(harness.state().banner.rows.is_empty());
        assert!(std::fs::read_to_string(&state).unwrap().contains(r#""items":[]"#));
        assert!(std::fs::read_to_string(&aside).unwrap().contains("a later tgradish"));
    }

    #[test]
    fn lays_the_window_out_as_last_time() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state").join("session.json");
        let mut first = harness(Config::default());
        first.state_mut().reopen(state.clone());
        first.state_mut().preview.share = 0.4;
        // the list, which shows with files
        let art = dir.path().join("art.png");
        crate::testing::square(&art, [255, 0, 0, 255]);
        first.state_mut().add(vec![art]);
        first.run_steps(2);
        // the list made wider, by its edge
        let edge = first.state().keeping.window.unwrap().list;
        let drag = |pos| egui::Event::PointerMoved(pos);
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let (from, to) = (egui::pos2(edge, 300.0), egui::pos2(edge + 60.0, 300.0));
        for event in [drag(from), press(from, true), drag(to), press(to, false)] {
            first.event(event);
            first.step();
        }
        first.run_steps(2);
        let window = first.state().keeping.window.unwrap();
        assert!((window.list - (edge + 60.0)).abs() <= 2.0, "{} from {edge}", window.list);
        first.state_mut().save_session();
        drop(first);

        // as it was, whatever the setting of opening files again
        let mut config = Config::default();
        config.gui.reopen_files = false;
        // read before the first frame is drawn, as the GUI starts
        let session = state.clone();
        let mut second =
            egui_kittest::Harness::builder().with_size([1280.0, 820.0]).build_eframe(move |_| {
                let mut app = App::with(config.clone(), None, Presets::builtin());
                app.reopen(session.clone());
                app
            });
        second.run_steps(2);
        assert_eq!(second.state().preview.share, 0.4);
        assert_eq!(second.state().keeping.window.unwrap().list, window.list);
        assert_eq!(session::window(&state).map(|window| window.list), Some(window.list));
    }

    #[test]
    fn reopens_the_files_of_last_time() {
        let dir = tempfile::tempdir().unwrap();
        let (art, gone) = (dir.path().join("art.png"), dir.path().join("gone.png"));
        square(&art, [255, 0, 0, 255]);
        square(&gone, [0, 0, 255, 255]);
        let state = dir.path().join("state").join("session.json");
        let mut config = Config::default();
        config.gui.output_dir = Some(dir.path().join("out"));
        let mut first = harness(config.clone());
        first.state_mut().reopen(state.clone());
        first.state_mut().add(vec![gone.clone(), art.clone()]);
        finish(&mut first);
        {
            let item = &mut first.state_mut().items[1];
            item.format = Format::Tgs;
            item.format_guessed = false;
            item.choices.target = telegram::Target::Emoji;
            item.choices.tgs.keep_canvas = Some(true);
        }
        first.run_steps(2);
        convert(&first);
        first.run_steps(2);
        finish(&mut first);
        first.state_mut().save_session();
        assert!(state.exists());
        drop(first);

        // a file goes before the next run
        std::fs::remove_file(&gone).unwrap();
        let mut second = harness(config);
        second.state_mut().reopen(state);
        // its result is read as frames are drawn, not as the GUI starts
        assert!(second.state().items[0].made.is_none());
        assert!(second.state().items[0].earlier.is_some());
        finish(&mut second);
        let app = second.state();
        assert_eq!(app.items.len(), 1);
        let item = &app.items[0];
        assert_eq!((item.inputs.as_slice(), item.format), (&[art][..], Format::Tgs));
        assert_eq!(item.choices.target, telegram::Target::Emoji);
        assert_eq!(item.choices.tgs.keep_canvas, Some(true));
        assert_eq!(app.selected, Some(item.id));
        // the result made with these settings is still the current one
        assert!(item.result_is_current());
        assert!(crate::testing::said(app).contains("1 file is gone"));
    }

    /// Set in the process [`rewords_what_it_shows_once_the_language_changes`]
    /// runs itself in.
    const REWORDING: &str = "TGRADISH_TEST_REWORDING";

    /// Every text drawn in the last frame.
    fn painted(harness: &egui_kittest::Harness<App>) -> Vec<String> {
        fn walk(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk(shape, texts)),
                egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        harness.output().shapes.iter().for_each(|clipped| walk(&clipped.shape, &mut texts));
        texts
    }

    /// What of `texts` is in Ukrainian's letters.
    fn cyrillic(texts: &[String]) -> Vec<&String> {
        let letter = |c: char| ('\u{400}'..='\u{4ff}').contains(&c);
        texts.iter().filter(|text| text.chars().any(letter)).collect()
    }

    /// What the GUI said and keeps showing, made in Ukrainian, is all in
    /// English once the language changes, as Settings changes it: a
    /// result's problems and warnings, as converting a TGS too large for
    /// Telegram finds them; a failure; the notices along the bottom; what
    /// checking ffmpeg found; and a sticker inspected. The language is the
    /// whole process's, so the test runs itself in a process of its own,
    /// where no other test runs meanwhile.
    #[test]
    fn rewords_what_it_shows_once_the_language_changes() {
        use tgradish_core::events::Warning as Warned;
        use tgradish_core::tgradish_tgs::normalise::Warning as Art;

        use crate::item::Conversion;
        use crate::jobs::{Done, Job, Status, Warning, failure, problems};
        use crate::l10n::later;
        use crate::testing::{ANY, fixed};

        if std::env::var_os(REWORDING).is_none() {
            let test = module_path!().split_once("::").map_or("", |(_, path)| path).to_owned()
                + "::rewords_what_it_shows_once_the_language_changes";
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--test-threads=1"])
                .env(REWORDING, "1")
                .env_remove(crate::l10n::VARIABLE)
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&output.stdout).into_owned()
                + &String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let _offered = crate::l10n::offering_translations(true);
        let dir = tempfile::tempdir().unwrap();
        let (art, other) = (dir.path().join("art.png"), dir.path().join("other.png"));
        square(&art, [255, 0, 0, 255]);
        square(&other, [0, 0, 255, 255]);
        let mut config = Config::default();
        config.gui.language = Some("uk".into());
        config.ffmpeg.choice = tgradish_core::ffmpeg::FfmpegChoice::System;
        config.ffmpeg.path = Some(dir.path().join("no-ffmpeg"));
        crate::l10n::choose(config.gui.language.as_deref());
        let mut harness = harness(config);
        harness.state_mut().add(vec![art, other]);
        finish(&mut harness);

        // a TGS result too large, of too many layers, at 30 fps, as the
        // one in Ukrainian whose problems stayed so
        let layers = vec![r#"{"ty":4,"shapes":[]}"#; 2700].join(",");
        let lottie = format!(r#"{{"fr":30,"ip":0,"op":60,"w":512,"h":512,"layers":[{layers}]}}"#);
        let (stats, found) = tgradish_core::tgradish_tgs::check::check(lottie.as_bytes(), None)
            .expect("the animation reads");
        let mut issues = vec![telegram::Issue::TooBig { bytes: 73_318, max: 65_536 }];
        issues.extend(telegram::check_lottie(found, &stats));
        let mut job = Job::waiting(dir.path().join("art.tgs"));
        job.progress.warnings = vec![
            Warning::SheetRefused { frames: 8 },
            Warning::Converting(Warned::Art(Art::ManyColours { colours: 4000 })),
            Warning::Converting(Warned::Trimmed { max: 3.0 }),
        ];
        job.status = Status::Done(Box::new(Done {
            output: dir.path().join("art.tgs"),
            bytes: 73_318,
            limit: 65_536,
            changed: true,
            attempt: None,
            spoofed: false,
            settled: false,
            json_bytes: Some(1_243_648),
            shapes: Some((2700, 0)),
            problems: problems(&issues),
            drawing: None,
        }));
        let item = &mut harness.state_mut().items[0];
        item.made = Some(Conversion::of(job, Format::Tgs, item.choices.clone()));
        // and another's conversion that failed
        let mut failed = Job::waiting(dir.path().join("other.tgs"));
        let nothing = tgradish_core::Error::NothingFits { smallest: 70_000, limit: 65_536 };
        failed.status = Status::Failed(failure(&nothing));
        let item = &mut harness.state_mut().items[1];
        item.failed = Some(Conversion::of(failed, Format::Tgs, item.choices.clone()));
        // notices along the bottom
        let empty = tgradish_core::Error::Clipboard(tgradish_core::ClipboardError::Empty);
        harness.state_mut().say(not_pasted(&empty));
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        harness.state_mut().say(session_unsaved(&dir.path().join("session.json"), &denied));
        harness.state_mut().say(Message::info(later!("files-gone", count = 2_usize)));
        // what checking the ffmpeg that isn't there finds
        harness.state_mut().dialogs.settings.open();
        harness.run_steps(10);
        harness.get_by_label(&fl!("check")).click_accesskit();
        let checked = fixed(&fl!("ffmpeg-not-found", details = ANY)).to_owned();
        for _ in 0..500 {
            harness.step();
            if painted(&harness).iter().any(|text| text.contains(&checked)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(painted(&harness).iter().any(|text| text.contains(&checked)));

        let id =
            |harness: &egui_kittest::Harness<App>, index: usize| harness.state().items[index].id;
        let seen = |harness: &mut egui_kittest::Harness<App>| {
            let mut texts = Vec::new();
            for index in [1, 0] {
                let id = id(harness, index);
                harness.state_mut().select(id);
                harness.run_steps(4);
                texts.extend(painted(harness));
            }
            texts
        };
        // all of it in Ukrainian first, the problems as the GUI words them
        let before = seen(&mut harness);
        let cost = || {
            fl!(
                "issue-cost",
                cost = 24_300_usize,
                limit = 24_000_usize,
                shapes = 0_usize,
                layers = 2700_usize,
                each = 9_usize
            )
        };
        assert!(before.iter().any(|text| text.contains(&cost())), "{before:?}");

        // the language changed as Settings changes it
        harness.state_mut().config.gui.language = Some("en-GB".into());
        crate::l10n::choose(Some("en-GB"));
        let mut after = seen(&mut harness);
        harness.state_mut().dialogs.settings = Default::default();
        harness.state_mut().dialogs.inspection =
            Some(crate::inspect::Inspection::of(&dir.path().join("gone.tgs")));
        after.extend(seen(&mut harness));
        assert_eq!(cyrillic(&after), Vec::<&String>::new());
        // and what it said is said again in English
        let said = [
            cost(),
            fl!("issue-too-big", size = "71.6 KiB", limit = "64.0 KiB"),
            fl!("issue-count", "layers", count = 2700_usize, limit = 1500_usize),
            fl!("issue-frame-rate", "accepted", fps = "30"),
            fl!("warned-trimmed", length = crate::widgets::seconds(3.0)),
            fl!("nothing-fits", limit = "64.0 KiB", smallest = "68.4 KiB"),
            fl!("nothing-to-paste", "why"),
            fl!("files-gone", count = 2_usize),
            fl!("ffmpeg-not-found", details = ANY),
            fl!("no-such-file", name = "gone.tgs"),
        ];
        for said in said {
            let said = fixed(&said).to_owned();
            assert!(after.iter().any(|text| text.contains(&said)), "{said:?} in {after:?}");
        }
    }
}
