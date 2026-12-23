//! The launcher window: a full-screen layer-shell overlay with a search box
//! that grows a result list as you type.
//!
//! [`Launcher`] lives for the whole daemon and owns the app index, history and
//! config. Each time it is shown it opens a fresh [`view::LauncherView`]
//! window, and hiding closes it, so every opening starts with an empty query.

use super::view;

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::base::Root;
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, ClipboardItem, Context, Entity, Pixels,
    PlatformDisplay, Point, Styled as _, WeakEntity, WindowBackgroundAppearance, WindowBounds,
    WindowId, WindowKind, WindowOptions, px, size, transparent_black,
};

use crate::apps::{self, App as DesktopApp};
use crate::clipboard::{Clip, Clipboard, ImageCapture};
use crate::commands::{self, Command};
use crate::compositor::{self, BuiltinCommand, Compositor, Op, Scope};
use crate::config::{self, Config, ThemeChoice};
use crate::emoji::{self, Emoji, EmojiFont};
use crate::history::{self, History};
use crate::icons;
use crate::ipc::{Request, TestInput};
use crate::items::{self, Action, Entry, Item};
use crate::launch;
use crate::nix;
use crate::search::Candidate;
use crate::systemd::{self, Unit};
use std::sync::Arc;

/// gpui-kit wraps every window in a client-side frame: a 20px shadow gutter
/// and a 1px border. GPUI reports layer surfaces as client-decorated, so the
/// overlay gets that frame too, and we push it past the output's edges.
const FRAME_INSET: Pixels = px(21.);

pub struct Launcher {
    pub(super) config: Config,
    config_stamp: config::Stamp,
    pub(super) apps: Rc<Vec<DesktopApp>>,
    /// Open windows, read from the compositor each time the launcher opens.
    windows: Vec<compositor::Window>,
    /// Workspaces and outputs, snapshotted when the launcher opens.
    pub(super) workspaces: Vec<compositor::Workspace>,
    pub(super) outputs: Vec<compositor::Output>,
    /// The workspace focused when the launcher opened.
    focused_workspace: Option<String>,
    /// The configured commands, built-in ones included.
    pub(super) commands: Rc<Vec<Command>>,
    /// Focus captured before the overlay receives keyboard focus.
    focused_window: Option<compositor::FocusedWindow>,
    /// The compositor the launcher is running under, detected on each open.
    pub(super) compositor: Arc<dyn Compositor>,
    /// systemd services, listed again each time the launcher opens.
    units: Vec<Unit>,
    /// The nixpkgs packages `nix ` searches, from the daily download.
    pub(super) nix_packages: Rc<Vec<nix::Package>>,
    /// What the ranker matches, parallel to `nix_packages`.
    pub(super) nix_candidates: Rc<Vec<Candidate>>,
    pub(super) nix_status: NixStatus,
    /// The cache file `nix_packages` came from.
    nix_cache: Option<std::path::PathBuf>,
    /// When the list was last fetched, so a failure is not retried on every
    /// opening.
    nix_attempt: Option<Instant>,
    /// Everything searchable, rebuilt when apps or windows change.
    pub(super) entries: Rc<Vec<Entry>>,
    fingerprint: Vec<config::FileStamp>,
    pub(super) indexing: bool,
    pub(super) history: History,
    pub(super) clipboard: Option<Clipboard>,
    /// Clipboard history, newest first, refreshed after each copy.
    pub(super) clips: Rc<Vec<Clip>>,
    /// Every emoji, in the configured skin tone.
    pub(super) emojis: Rc<Vec<Emoji>>,
    /// The colour emoji font the picker draws images from; loaded in the
    /// background, and `None` until then or if there is none.
    pub(super) emoji_font: Option<std::sync::Arc<EmojiFont>>,
    /// Where the next window opens.
    open_on: Start,
    window: Option<AnyWindowHandle>,
    /// The open window's content, for test input.
    view: Option<WeakEntity<view::LauncherView>>,
    opening: bool,
    hide_when_open: bool,
    /// Last failed compositor action, shown in the launcher.
    pub(super) action_error: Option<String>,
    /// A focus-dependent command held until this overlay is actually closed.
    pending_command: Option<PendingCommand>,
}

#[derive(Clone, Debug, PartialEq)]
struct PendingCommand {
    overlay_window: WindowId,
    command: BuiltinCommand,
    window_id: Option<compositor::WindowId>,
    is_floating: bool,
}

fn take_pending_for_closed_window(
    pending: &mut Option<PendingCommand>,
    closed_window: WindowId,
) -> Option<PendingCommand> {
    if pending
        .as_ref()
        .is_some_and(|command| command.overlay_window == closed_window)
    {
        pending.take()
    } else {
        None
    }
}

fn focused_window_for_open(
    result: std::io::Result<Option<compositor::FocusedWindow>>,
) -> (Option<compositor::FocusedWindow>, Option<String>) {
    match result {
        Ok(snapshot) => (snapshot, None),
        Err(err) => (
            None,
            Some(format!("Could not read the focused window: {err}")),
        ),
    }
}

impl Launcher {
    pub fn new(cx: &mut Context<Self>) -> Self {
        // Forget a window the compositor closed under us.
        observe_window_closed_by_id(cx);
        let config = config::load();
        let clipboard = config.clipboard.enabled.then(|| {
            let (tx, rx) = async_channel::bounded::<()>(1);
            let image_capture = if config.clipboard.images {
                ImageCapture::IncludeImages
            } else {
                ImageCapture::TextOnly
            };
            let clipboard =
                Clipboard::start(config.clipboard.max_entries, image_capture, move || {
                    _ = tx.try_send(());
                });
            cx.spawn(async move |this, cx| {
                while rx.recv().await.is_ok() {
                    if this.update(cx, |this, cx| this.refresh_clips(cx)).is_err() {
                        break;
                    }
                }
            })
            .detach();
            clipboard
        });
        let clips = Rc::new(clipboard.as_ref().map(Clipboard::clips).unwrap_or_default());
        let emojis = Rc::new(emoji::all(config.emoji.skin_tone));
        let compositor = compositor::detect();
        let commands = Rc::new(commands::resolve(&config.commands, compositor.name()));
        let mut this = Self {
            config,
            config_stamp: config::stamp(),
            apps: Rc::new(Vec::new()),
            windows: Vec::new(),
            workspaces: Vec::new(),
            outputs: Vec::new(),
            focused_workspace: None,
            commands,
            focused_window: None,
            units: Vec::new(),
            nix_packages: Rc::new(Vec::new()),
            nix_candidates: Rc::new(Vec::new()),
            nix_status: NixStatus::Ready,
            nix_cache: None,
            nix_attempt: None,
            entries: Rc::new(Vec::new()),
            fingerprint: Vec::new(),
            indexing: false,
            history: History::load(),
            clipboard,
            clips,
            emojis,
            emoji_font: None,
            open_on: Start::Search,
            window: None,
            view: None,
            opening: false,
            hide_when_open: false,
            action_error: None,
            pending_command: None,
            compositor,
        };
        this.refresh_index(cx);
        this.load_emoji_font(cx);
        this
    }

    pub fn handle(&mut self, request: Request, cx: &mut Context<Self>) {
        match request {
            Request::Toggle if self.window.is_some() || self.opening => self.hide(cx),
            Request::Toggle | Request::Show => self.show(cx),
            Request::Clipboard | Request::Emoji => {
                let start = if request == Request::Clipboard {
                    if self.clipboard.is_none() {
                        eprintln!("rockhopper: clipboard history is turned off");
                    }
                    Start::Clipboard
                } else {
                    Start::Emoji
                };
                // An open launcher is replaced so it starts there.
                self.hide(cx);
                self.open_on = start;
                self.show(cx);
            }
            Request::Hide => self.hide(cx),
            Request::Test(input) => self.test_input(input, cx),
            Request::Quit => {
                crate::ipc::remove_socket();
                cx.quit();
            }
        }
    }

    fn show_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.show(cx);
        self.action_error = Some(message);
        cx.notify();
    }

    pub fn show(&mut self, cx: &mut Context<Self>) {
        self.hide_when_open = false;
        self.action_error = None;
        if self.window.is_some() || self.opening {
            return;
        }
        let start = match std::mem::replace(&mut self.open_on, Start::Search) {
            Start::Clipboard if self.clipboard.is_none() => Start::Search,
            start => start,
        };
        let stamp = config::stamp();
        if stamp != self.config_stamp {
            self.config_stamp = stamp;
            let config = config::load();
            let emoji_changed = config.emoji != self.config.emoji;
            self.commands = Rc::new(commands::resolve(&config.commands, self.compositor.name()));
            self.config = config;
            if emoji_changed {
                self.load_emoji_font(cx);
            }
        }
        // Asked on a thread of its own while the window is created, so the
        // two waits overlap.
        let snapshot = {
            let compositor = self.compositor.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || _ = tx.send(compositor.snapshot()));
            rx
        };
        let options = self.window_options(KeyboardInteractivity::Exclusive, cx);
        // Deferred: the view reads this launcher while it is built, which it
        // cannot do inside this update.
        self.opening = true;
        let launcher = cx.entity();
        cx.defer(move |cx| {
            let opened = open_view(&launcher, start, options, cx);
            launcher.update(cx, |this, cx| {
                this.opening = false;
                // The window is not on screen before control returns to the
                // event loop, so this still sees the focus from before the
                // launcher takes it: the window that window commands act on.
                if let Ok(snapshot) = snapshot.recv() {
                    this.apply_snapshot(snapshot, cx);
                }
                match opened {
                    Ok((handle, view)) => {
                        this.window = Some(handle);
                        this.view = Some(view);
                        // Hidden while it was opening.
                        if this.hide_when_open {
                            this.hide_when_open = false;
                            this.hide(cx);
                        }
                    }
                    Err(err) => {
                        eprintln!("rockhopper: could not open the launcher window: {err:#}")
                    }
                }
                // None of these are needed for the first frame.
                this.refresh_index(cx);
                this.refresh_units(cx);
                this.refresh_nix(cx);
            });
        });
    }

    /// Open the launcher window and close it again before it reaches the
    /// screen. Finding the GPU, compiling the shaders and loading the fonts
    /// happen once per process, and would otherwise all delay the first
    /// opening.
    pub fn warm_up(&mut self, cx: &mut Context<Self>) {
        let options = self.window_options(KeyboardInteractivity::None, cx);
        let launcher = cx.entity();
        cx.defer(move |cx| {
            let started = Instant::now();
            match open_view(&launcher, Start::Search, options, cx) {
                Ok((handle, _)) => {
                    // Before the compositor's first configure is handled, so
                    // nothing is ever shown.
                    _ = handle.update(cx, |_, window, _| window.remove_window());
                    eprintln!("rockhopper: ready to open after {:?}", started.elapsed());
                }
                Err(err) => eprintln!("rockhopper: could not prepare the window: {err:#}"),
            }
        });
    }

    fn apply_snapshot(&mut self, snapshot: compositor::Snapshot, cx: &mut Context<Self>) {
        let (focused, error) = focused_window_for_open(snapshot.focused_window);
        if let Some(message) = error {
            eprintln!("rockhopper: {message}");
            // An error the launcher was reopened to show matters more.
            self.action_error.get_or_insert(message);
            cx.notify();
        }
        self.focused_window = focused;
        self.windows = snapshot.windows;
        self.workspaces = snapshot.workspaces;
        self.outputs = snapshot.outputs;
        self.focused_workspace = self
            .workspaces
            .iter()
            .find(|workspace| workspace.is_focused)
            .map(|workspace| workspace.id.clone());
        self.rebuild_entries();
    }

    /// Apply the configured theme and describe the window for the output it
    /// should open on.
    fn window_options(
        &self,
        keyboard_interactivity: KeyboardInteractivity,
        cx: &mut Context<Self>,
    ) -> WindowOptions {
        match self.config.appearance.theme {
            ThemeChoice::System => Theme::sync_system_appearance(None, cx),
            ThemeChoice::Light => Theme::change(ThemeMode::Light, None, cx),
            ThemeChoice::Dark => Theme::change(ThemeMode::Dark, None, cx),
        }

        // Cover the whole output, so the backdrop can dim it and catch clicks
        // outside the panel. The renderer cannot start at the zero size that
        // would let the compositor pick, so open at the output's size, grown
        // by the frame gpui-kit draws (see FRAME_INSET) and pulled back by
        // negative margins so the frame lies off-screen.
        let display = target_display(
            self.config.appearance.output.as_deref(),
            || self.compositor.focused_output(),
            cx,
        );
        let output = display
            .as_ref()
            .map_or(size(px(1920.), px(1080.)), |d| d.bounds().size);
        WindowOptions {
            titlebar: None,
            display_id: display.as_ref().map(|d| d.id()),
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Point::default(),
                size: size(
                    output.width + FRAME_INSET * 2.,
                    output.height + FRAME_INSET * 2.,
                ),
            })),
            app_id: Some("rockhopper".into()),
            window_background: WindowBackgroundAppearance::Transparent,
            kind: WindowKind::LayerShell(LayerShellOptions {
                namespace: "rockhopper".into(),
                layer: Layer::Overlay,
                anchor: Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                exclusive_zone: Some(px(-1.)),
                margin: Some((-FRAME_INSET, -FRAME_INSET, -FRAME_INSET, -FRAME_INSET)),
                keyboard_interactivity,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// Apply test input to the open window, after this update, so the
    /// view's handlers can update the launcher in turn.
    fn test_input(&mut self, input: TestInput, cx: &mut Context<Self>) {
        let (Some(handle), Some(view)) = (self.window, self.view.clone()) else {
            eprintln!("rockhopper: test input with no window open");
            return;
        };
        cx.defer(move |cx| {
            _ = handle.update(cx, |_, window, cx| match input {
                TestInput::Type(text) => {
                    _ = view.update(cx, |view, cx| view.type_text(&text, window, cx));
                }
                TestInput::Key(key) => match view::test_action(&key) {
                    Some(action) => window.dispatch_action(action, cx),
                    None => eprintln!("rockhopper: unknown test key {key:?}"),
                },
            });
        });
    }

    pub fn hide(&mut self, cx: &mut Context<Self>) {
        if self.opening {
            self.hide_when_open = true;
        }
        let Some(handle) = self.window.take() else {
            return;
        };
        // Deferred: the request may come from inside that window's own update.
        cx.defer(move |cx| {
            _ = handle.update(cx, |_, window, _| window.remove_window());
        });
    }

    fn rebuild_entries(&mut self) {
        let mut entries = items::entries(
            &self.apps,
            &self.windows,
            &self.commands,
            self.clipboard.is_some(),
            self.compositor.as_ref(),
            self.focused_window.clone(),
        );
        entries.extend(items::unit_entries(&self.units));
        self.entries = Rc::new(entries);
    }

    /// List services in the background; they appear when systemd answers.
    fn refresh_units(&mut self, cx: &mut Context<Self>) {
        if !self.config.systemd.enabled {
            if !self.units.is_empty() {
                self.units.clear();
                self.rebuild_entries();
            }
            return;
        }
        let buses: &[systemd::Bus] = if self.config.systemd.system {
            &[systemd::Bus::User, systemd::Bus::System]
        } else {
            &[systemd::Bus::User]
        };
        let buses = buses.to_vec();
        cx.spawn(async move |this, cx| {
            let units = cx
                .background_spawn(async move {
                    let mut units = Vec::new();
                    for bus in buses {
                        match systemd::list(bus) {
                            Ok(found) => units.extend(found),
                            Err(err) => eprintln!(
                                "rockhopper: could not list {} services: {err}",
                                bus.label()
                            ),
                        }
                    }
                    units
                })
                .await;
            _ = this.update(cx, |this, cx| {
                this.units = units;
                this.rebuild_entries();
                cx.notify();
            });
        })
        .detach();
    }

    /// Read the cached package list, and fetch a new one when it is more than
    /// a day old. Both happen in the background.
    fn refresh_nix(&mut self, cx: &mut Context<Self>) {
        if !self.config.nix.enabled || !nix::is_installed() {
            return;
        }
        let channel = self.config.nix.channel.clone();
        let path = nix::cache_path(&channel);
        let load = self.nix_cache.as_ref() != Some(&path);
        let fetch = nix::is_stale(&path, std::time::SystemTime::now())
            && self.nix_status != NixStatus::Downloading
            && self
                .nix_attempt
                .is_none_or(|at| at.elapsed() >= NIX_RETRY_AFTER);
        if !load && !fetch {
            return;
        }
        if load {
            self.nix_cache = Some(path.clone());
            self.set_nix_packages(NixList::default());
        }
        if fetch {
            self.nix_attempt = Some(Instant::now());
            self.nix_status = NixStatus::Downloading;
        }
        cx.spawn(async move |this, cx| {
            if load {
                let from = path.clone();
                if let Ok(list) = cx
                    .background_spawn(async move { NixList::load(&from) })
                    .await
                {
                    _ = this.update(cx, |this, cx| {
                        this.set_nix_packages(list);
                        cx.notify();
                    });
                }
            }
            if !fetch {
                return;
            }
            let to = path.clone();
            let fetched = cx
                .background_spawn(async move { nix::refresh(&channel, &to) })
                .await;
            let packages = match &fetched {
                Ok(()) => cx
                    .background_spawn(async move { NixList::load(&path) })
                    .await
                    .ok(),
                Err(_) => None,
            };
            _ = this.update(cx, |this, cx| {
                match fetched {
                    Ok(()) => this.nix_status = NixStatus::Ready,
                    Err(err) => {
                        eprintln!("rockhopper: nix package list: {err}");
                        this.nix_status = NixStatus::Failed(err.to_string());
                    }
                }
                if let Some(packages) = packages {
                    this.set_nix_packages(packages);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_nix_packages(&mut self, list: NixList) {
        self.nix_candidates = Rc::new(list.candidates);
        self.nix_packages = Rc::new(list.packages);
    }

    /// Run a package with `nix run`, in a terminal when asked, and close.
    /// What it prints is not shown; a failure shows in the journal.
    pub(super) fn run_nix(&mut self, attr: &str, in_terminal: bool, cx: &mut Context<Self>) {
        let command = nix::run_command(&self.config.nix.flake, attr);
        let argv: Vec<String> = if in_terminal {
            self.config
                .terminal
                .iter()
                .cloned()
                .chain(command)
                .collect()
        } else {
            command
        };
        let result = launch::run_scoped(
            &argv,
            &format!("nix-{attr}"),
            &format!("nix run {attr}"),
            &self.config,
        );
        if result.is_ok() {
            self.history.record(&nix_history_key(attr), history::now());
        }
        self.finish_window_action(result, &format!("nix run {attr}"), cx);
    }

    /// Run `op` on `unit`, keeping the launcher open until systemd answers so
    /// a failure shows in it.
    fn run_unit(&mut self, unit: Unit, op: systemd::UnitOp, cx: &mut Context<Self>) {
        let key = Item::Service(unit.clone()).history_key(&self.apps);
        cx.spawn(async move |this, cx| {
            let target = unit.clone();
            let result = cx.background_spawn(async move { target.run(op) }).await;
            _ = this.update(cx, |this, cx| {
                if result.is_ok()
                    && let Some(key) = key
                {
                    this.history.record(&key, history::now());
                }
                this.finish_window_action(result, unit.short_name(), cx);
            });
        })
        .detach();
    }

    fn refresh_clips(&mut self, cx: &mut Context<Self>) {
        if let Some(clipboard) = &self.clipboard {
            self.clips = Rc::new(clipboard.clips());
            cx.notify();
        }
    }

    pub(super) fn clip_image(&self, id: u64) -> Option<std::sync::Arc<Vec<u8>>> {
        self.clipboard.as_ref()?.image(id)
    }

    pub(super) fn copy_clip(&mut self, clip: &Clip, cx: &mut Context<Self>) {
        if let Some(clipboard) = &self.clipboard
            && let Err(err) = clipboard.copy(clip)
        {
            eprintln!("rockhopper: could not copy that entry: {err}");
        }
        self.history.record("rockhopper:clipboard", history::now());
        self.hide(cx);
    }

    /// Copy `text`, through the clipboard watcher when there is one so it
    /// outlives this window, and close.
    pub(super) fn copy_text(
        &mut self,
        text: &str,
        history_key: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let copied = match &self.clipboard {
            Some(clipboard) => clipboard.copy_text(text),
            None => Err(std::io::Error::other("no clipboard watcher")),
        };
        if copied.is_err() {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        }
        if let Some(key) = history_key {
            self.history.record(&key, history::now());
        }
        self.hide(cx);
    }

    /// Load the colour emoji font in the background, and with it the list
    /// of emoji it can draw: newer emoji than the font knows would show as
    /// blank boxes.
    fn load_emoji_font(&mut self, cx: &mut Context<Self>) {
        let configured = self.config.emoji.font.clone();
        let tone = self.config.emoji.skin_tone;
        cx.spawn(async move |this, cx| {
            let (font, emojis) = cx
                .background_spawn(async move {
                    let font = EmojiFont::load(configured.as_deref());
                    let mut emojis = emoji::all(tone);
                    if let Some(font) = &font {
                        emojis.retain(|e| font.draws(e.glyph));
                    }
                    (font, emojis)
                })
                .await;
            match &font {
                Some(font) => eprintln!("rockhopper: drawing emoji from {}", font.family),
                None => eprintln!(
                    "rockhopper: no colour emoji font found; emoji are drawn as text. Install Noto Color Emoji or set emoji.font"
                ),
            }
            _ = this.update(cx, |this, cx| {
                this.emoji_font = font.map(std::sync::Arc::new);
                // Unless the skin tone changed meanwhile, which reloads.
                if this.config.emoji.skin_tone == tone {
                    this.emojis = Rc::new(emojis);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn delete_clip(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(clipboard) = &self.clipboard {
            clipboard.delete(id);
        }
        self.refresh_clips(cx);
    }

    pub(super) fn clear_clips(&mut self, cx: &mut Context<Self>) {
        if let Some(clipboard) = &self.clipboard {
            clipboard.clear();
        }
        self.refresh_clips(cx);
    }

    /// Run a built-in command against the window captured when the launcher
    /// opened. Focus-dependent commands wait until the overlay closes and the
    /// compositor restores focus to that same window.
    fn perform_builtin(
        &mut self,
        command: BuiltinCommand,
        window_id: Option<compositor::WindowId>,
        is_floating: bool,
        cx: &mut Context<Self>,
    ) {
        self.action_error = None;
        let label = command.name(is_floating).to_owned();
        if command.scope == Scope::Window {
            match self.compositor.run_builtin(command, window_id.as_deref()) {
                Ok(()) => {
                    self.history.record(command.key, history::now());
                    self.hide(cx);
                }
                Err(err) => {
                    let message = format!("{label}: {err}");
                    eprintln!("rockhopper: {message}");
                    self.action_error = Some(message);
                    cx.notify();
                }
            }
            return;
        }

        let Some(handle) = self.window else {
            let message = format!("{label}: the launcher window is not open");
            self.action_error = Some(message);
            cx.notify();
            return;
        };
        self.pending_command = Some(PendingCommand {
            overlay_window: handle.window_id(),
            command,
            window_id,
            is_floating,
        });
        self.hide(cx);
    }

    fn run_pending_command(&mut self, pending: PendingCommand, cx: &mut Context<Self>) {
        let PendingCommand {
            command,
            window_id,
            is_floating,
            ..
        } = pending;
        let label = command.name(is_floating).to_owned();
        let compositor = self.compositor.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    if command.scope == Scope::Focused {
                        let expected = window_id.ok_or_else(|| {
                            std::io::Error::other("no focused window was captured")
                        })?;
                        let deadline = Instant::now() + Duration::from_secs(1);
                        while compositor.focused_window()?.map(|window| window.id)
                            != Some(expected.clone())
                        {
                            if Instant::now() >= deadline {
                                return Err(std::io::Error::other(
                                    "focus did not return to the captured window; command was not sent",
                                ));
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                    compositor.run_builtin(command, None)
                })
                .await;
            match result {
                Ok(()) => {
                    _ = this.update(cx, |launcher, _| {
                        launcher.history.record(command.key, history::now());
                    });
                }
                Err(err) => {
                    let message = format!("{label}: {err}");
                    eprintln!("rockhopper: {message}");
                    _ = this.update(cx, |launcher, cx| launcher.show_error(message, cx));
                }
            }
        })
        .detach();
    }

    /// Carry out `action` on `item`. Most actions close the launcher; those
    /// that change the list in place leave it open.
    pub(super) fn perform(&mut self, item: &Item, action: Action, cx: &mut Context<Self>) {
        if let (
            Item::Builtin {
                command,
                window_id,
                is_floating,
            },
            Action::Primary,
        ) = (item, action)
        {
            self.perform_builtin(*command, window_id.clone(), *is_floating, cx);
            return;
        }
        let result = match (item, action) {
            (Item::App(i), Action::Primary) => {
                let app = &self.apps[*i];
                let policy = if self.config.launcher.focus_existing {
                    items::AppLaunchPolicy::PreferExisting
                } else {
                    items::AppLaunchPolicy::AlwaysLaunch
                };
                match items::choose_app_open(
                    app,
                    &self.windows,
                    policy,
                    items::AppLaunchIntent::Default,
                ) {
                    items::AppOpen::FocusWindow(id) => self.compositor.focus_window(&id),
                    items::AppOpen::Launch => launch::launch(app, &self.config),
                }
            }
            (Item::App(i), Action::NewInstance) => {
                let app = &self.apps[*i];
                launch::launch(app, &self.config)
                    .inspect(|()| self.history.record(&app.id, history::now()))
            }
            (Item::App(i), Action::Desktop(n)) => {
                let app = &self.apps[*i];
                launch::launch_argv(app, &app.actions[n].argv, &self.config)
            }
            (Item::App(i), Action::CopyCommand) => {
                cx.write_to_clipboard(ClipboardItem::new_string(self.apps[*i].argv.join(" ")));
                Ok(())
            }
            (Item::Window { window, .. }, Action::Primary) => {
                self.compositor.focus_window(&window.id)
            }
            (Item::Window { app: Some(a), .. }, Action::NewInstance) => {
                let app = &self.apps[*a];
                launch::launch(app, &self.config)
                    .inspect(|()| self.history.record(&app.id, history::now()))
            }
            (Item::Window { window, .. }, Action::CloseWindow) => {
                let closed = self.compositor.close_window(&window.id);
                if closed.is_ok() {
                    self.windows.retain(|w| w.id != window.id);
                    self.rebuild_entries();
                    cx.notify();
                }
                self.finish_window_action(closed, "Close Window", cx);
                return;
            }
            (Item::Window { window, .. }, Action::CopyTitle) => {
                cx.write_to_clipboard(ClipboardItem::new_string(window.title.clone()));
                Ok(())
            }
            (Item::Window { window, .. }, Action::ToggleFullscreen) => {
                self.compositor.window_op(&window.id, Op::ToggleFullscreen)
            }
            (Item::Window { window, .. }, Action::ToggleWindowedFullscreen) => self
                .compositor
                .window_op(&window.id, Op::ToggleWindowedFullscreen),
            (Item::Window { window, .. }, Action::ToggleFloating) => {
                self.compositor.window_op(&window.id, Op::ToggleFloating)
            }
            (Item::Window { window, .. }, Action::CenterWindow) => {
                self.compositor.window_op(&window.id, Op::Center)
            }
            (Item::Window { window, .. }, Action::SetWidthThird) => self
                .compositor
                .window_op(&window.id, Op::SetWidth(1.0 / 3.0)),
            (Item::Window { window, .. }, Action::SetWidthHalf) => {
                self.compositor.window_op(&window.id, Op::SetWidth(0.5))
            }
            (Item::Window { window, .. }, Action::SetWidthTwoThirds) => self
                .compositor
                .window_op(&window.id, Op::SetWidth(2.0 / 3.0)),
            (Item::Window { window, .. }, Action::SetWidthFull) => {
                self.compositor.window_op(&window.id, Op::SetWidth(1.0))
            }
            (Item::Window { window, .. }, Action::BringToThisWorkspace) => {
                self.focused_workspace.clone().map_or_else(
                    || Err(std::io::Error::other("no focused workspace was recorded")),
                    |workspace| {
                        self.compositor
                            .move_window_to_workspace(&window.id, &workspace)
                    },
                )
            }
            (Item::Window { .. }, Action::MoveToWorkspace | Action::MoveToMonitor) => Err(
                std::io::Error::other("choose a workspace or monitor from its picker"),
            ),
            (Item::Window { window, .. }, Action::ScreenshotWindow) => {
                self.compositor.window_op(&window.id, Op::Screenshot)
            }
            (Item::Service(unit), Action::Primary | Action::Restart) => {
                if let Some(op) = items::unit_op(unit, action) {
                    self.run_unit(unit.clone(), op, cx);
                }
                return;
            }
            (Item::Service(unit), Action::ShowLogs) => {
                let argv: Vec<String> = self
                    .config
                    .terminal
                    .iter()
                    .cloned()
                    .chain(unit.logs_command())
                    .collect();
                crate::system::spawn(&argv)
            }
            (Item::Service(unit), Action::CopyName) => {
                cx.write_to_clipboard(ClipboardItem::new_string(unit.name.clone()));
                Ok(())
            }
            (Item::System(cmd), Action::Primary) => cmd.run(&self.config, self.compositor.as_ref()),
            (
                Item::Command {
                    command, window, ..
                },
                Action::Primary,
            ) => {
                self.history.record(&command.history_key(), history::now());
                return self.run_command(command, window.as_ref(), cx);
            }
            (Item::Window { window, .. }, Action::Command(n)) => {
                let Some(command) = self.commands.get(n).cloned() else {
                    return;
                };
                return self.run_command(&command, Some(window), cx);
            }
            (_, Action::Forget) => {
                if let Some(key) = item.history_key(&self.apps) {
                    self.history.forget(&key);
                }
                cx.notify();
                return;
            }
            (item, action) => {
                eprintln!("rockhopper: {action:?} does not apply to {item:?}");
                return;
            }
        };
        // Primary app activation counts for ranking whether it launched or focused a window.
        let records_usage = matches!(action, Action::Primary | Action::Desktop(_));
        if result.is_ok()
            && records_usage
            && let Some(key) = item.history_key(&self.apps)
        {
            self.history.record(&key, history::now());
        }
        if matches!(item, Item::Window { .. }) {
            self.finish_window_action(result, "Window action", cx);
            return;
        }
        report(result, item, &self.apps);
        self.hide(cx);
    }

    /// Finish a window action, leaving the launcher open with an error on
    /// failure and hiding it after success.
    pub(super) fn finish_window_action(
        &mut self,
        result: std::io::Result<()>,
        label: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        match result {
            Ok(()) => {
                self.action_error = None;
                self.hide(cx);
                true
            }
            Err(err) => {
                let message = format!("{label}: {err}");
                eprintln!("rockhopper: {message}");
                self.action_error = Some(message);
                cx.notify();
                false
            }
        }
    }

    /// Close, then run `command` on `window`: commands that act on the
    /// focused window without naming it need the launcher's focus gone.
    fn run_command(
        &mut self,
        command: &Command,
        window: Option<&compositor::Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(argv) = command.argv(window) else {
            eprintln!("rockhopper: {}: no window to act on", command.name);
            return;
        };
        self.hide(cx);
        let name = command.name.clone();
        // After hide's own deferred close.
        cx.defer(move |_| {
            if let Err(err) = crate::system::spawn(&argv) {
                eprintln!("rockhopper: {name}: {err}");
            }
        });
    }

    /// Rescan desktop entries in the background when their directories
    /// changed since the last scan.
    fn refresh_index(&mut self, cx: &mut Context<Self>) {
        if self.indexing {
            return;
        }
        self.indexing = true;
        let known = self.fingerprint.clone();
        let icon_theme = self.config.icon_theme.clone();
        cx.spawn(async move |this, cx| {
            let changed = cx
                .background_spawn(async move {
                    let started = Instant::now();
                    let dirs = apps::application_dirs();
                    let fingerprint = apps::fingerprint(&dirs);
                    if fingerprint == known {
                        return None;
                    }
                    let mut found = apps::scan(&dirs, &apps::Env::current());
                    let theme = icons::theme(icon_theme.as_deref());
                    icons::resolve_all(&mut found, theme.as_deref());
                    eprintln!(
                        "rockhopper: indexed {} apps in {:?}",
                        found.len(),
                        started.elapsed()
                    );
                    Some((found, fingerprint))
                })
                .await;
            _ = this.update(cx, |this, cx| {
                this.indexing = false;
                if let Some((found, fingerprint)) = changed {
                    this.apps = Rc::new(found);
                    this.rebuild_entries();
                    this.fingerprint = fingerprint;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

/// Packages and what the ranker matches for each. Built off the main thread:
/// with 34,000 packages it takes long enough to drop frames.
#[derive(Default)]
struct NixList {
    packages: Vec<nix::Package>,
    candidates: Vec<Candidate>,
}

impl NixList {
    fn load(path: &std::path::Path) -> std::io::Result<Self> {
        let packages = nix::load(path)?;
        let candidates = packages
            .iter()
            .map(|package| Candidate {
                name: package.attr.clone(),
                secondary: package
                    .main_program
                    .iter()
                    .chain((!package.description.is_empty()).then_some(&package.description))
                    .cloned()
                    .collect(),
                key: Some(nix_history_key(&package.attr)),
            })
            .collect();
        Ok(Self {
            packages,
            candidates,
        })
    }
}

/// How the nixpkgs package list stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NixStatus {
    Ready,
    Downloading,
    Failed(String),
}

/// A failed download is not tried again for this long.
const NIX_RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

pub(super) fn nix_history_key(attr: &str) -> String {
    format!("nix:{attr}")
}

/// Where a window opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    Search,
    Clipboard,
    Emoji,
}

fn report(result: std::io::Result<()>, item: &Item, apps: &[DesktopApp]) {
    if let Err(err) = result {
        eprintln!("rockhopper: {}: {err}", item.title(apps));
    }
}

/// Create the launcher window with a fresh view in it.
fn open_view(
    launcher: &Entity<Launcher>,
    start: Start,
    options: WindowOptions,
    cx: &mut App,
) -> gpui_kit::Result<(AnyWindowHandle, WeakEntity<view::LauncherView>)> {
    let mut weak = WeakEntity::new_invalid();
    let handle = cx.open_window(options, |window, cx| {
        let view = cx.new(|cx| view::LauncherView::new(launcher.clone(), start, window, cx));
        weak = view.downgrade();
        // gpui-kit's root paints the theme background; the backdrop is ours
        // to draw.
        cx.new(|cx| Root::new(view, window, cx).bg(transparent_black()))
    })?;
    Ok((handle.into(), weak))
}

/// The configured output, else the one the compositor says has focus, else the
/// primary. The compositor is asked only when its answer can matter.
fn target_display(
    configured: Option<&str>,
    focused: impl FnOnce() -> Option<String>,
    cx: &gpui_kit::App,
) -> Option<Rc<dyn PlatformDisplay>> {
    let by_name = |name: String| {
        let uuid = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, name.as_bytes());
        cx.displays()
            .into_iter()
            .find(|d| d.uuid().is_ok_and(|u| u == uuid))
    };
    configured
        .map(str::to_owned)
        .and_then(by_name)
        .or_else(|| {
            (cx.displays().len() > 1)
                .then(focused)
                .flatten()
                .and_then(by_name)
        })
        .or_else(|| cx.primary_display())
}

fn observe_window_closed_by_id(cx: &mut Context<Launcher>) {
    let this = cx.weak_entity();
    cx.on_window_closed(move |cx, id| {
        _ = this.update(cx, |this, cx| {
            if this.window.is_some_and(|w| w.window_id() == id) {
                this.window = None;
            }
            if let Some(pending) = take_pending_for_closed_window(&mut this.pending_command, id) {
                this.run_pending_command(pending, cx);
            }
        });
    })
    .detach();
}

#[cfg(test)]
mod searchable_command_tests {
    use super::{PendingCommand, focused_window_for_open, take_pending_for_closed_window};
    use crate::compositor::niri::BUILTIN_COMMANDS;
    use crate::compositor::{BuiltinCommand, Scope};
    use gpui_kit::WindowId;

    #[test]
    fn failed_initial_focus_read_becomes_a_launcher_error() {
        let (snapshot, error) =
            focused_window_for_open(Err(std::io::Error::other("compositor socket unavailable")));

        assert_eq!(snapshot, None);
        assert_eq!(
            error.as_deref(),
            Some("Could not read the focused window: compositor socket unavailable")
        );
    }

    #[test]
    fn focus_dependent_commands_wait_for_their_overlay_close_event() {
        let command: BuiltinCommand = *BUILTIN_COMMANDS
            .iter()
            .find(|command| command.scope == Scope::Focused)
            .unwrap();
        let pending = PendingCommand {
            overlay_window: WindowId::from(11),
            command,
            window_id: Some("41".into()),
            is_floating: false,
        };
        let mut queued = Some(pending.clone());

        assert!(take_pending_for_closed_window(&mut queued, WindowId::from(12)).is_none());
        assert_eq!(queued, Some(pending.clone()));
        assert_eq!(
            take_pending_for_closed_window(&mut queued, WindowId::from(11)),
            Some(pending)
        );
        assert!(queued.is_none());
    }
}
