//! winit handler and view state. Everything is event driven (`ControlFlow::Wait`).

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{Window, WindowId};

use crate::cache::{self, Analysis, OcrState};
use crate::config::{self, premultiply, AutoIndex, Config};
use crate::keys::{self, Command, KeyState, Keymap, Mode};
use crate::layout::{page_px, tile_grid, Book, Layout};
use crate::links::{hint_labels, open_external, Jumplist, LinkInfo, Target, HINT_ALPHABET};
use crate::recolor::Recolor;
use crate::previews::{Kind, Ref};
use crate::pstore::Store;
use crate::imagemap::Ovr;
use crate::render::{Cmd, ImagePick, PreviewReq, RenderHandle, Request, Response, SearchReq, SnipReq, Tile, TileCache, TileKey, Toggled};
use crate::search::{case_sensitive, Hit, Search};
use crate::text::TextRenderer;
use crate::ui::browse;
use crate::ui::help::Help;
use crate::ui::pick::{self, Act, Group, Pick, PickItem, PickKind};
use crate::ui::plist::{self, PList};
use crate::db::{self, Db};
use crate::ext::{self, Ext, SharedInfo};
use crate::synctex;
use crate::pages;
use crate::ui::popup::{self, Popup};
use crate::ui::pin::Pin;
use crate::ui::select::{self, Ch, Highlight, Selection};

mod chem;
mod hl;
mod pin;
pub use hl::write_highlights;
use crate::ui::index::{self, Index, Item};
use crate::worker::{Job, Msg};
use crate::ui::input::{History, InputBar};
use crate::ui::statusbar::{self, Status};
use crate::ui::{fg, over, pm, Canvas};

static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
static FIRST_TILE: std::sync::Once = std::sync::Once::new();

fn debug() -> bool {
    static D: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *D.get_or_init(|| std::env::var_os("STRATA_DEBUG").is_some())
}

const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 10.0;
const HIT_COLOR: [u8; 3] = [0xf9, 0xe2, 0xaf];
const CUR_HIT_COLOR: [u8; 3] = [0xfa, 0xb3, 0x87];

enum Overlay {
    None,
    Input(InputBar),
    Help(Help),
    Hints(Hints),
    List(PList),
    Pick(Pick),
}

struct HintItem {
    page: u32,
    rect: [f32; 4],
    label: String,
    target: Target,
    /// Preview hints open this target's popup instead of following `target`.
    pv: Option<u32>,
}

struct Hints {
    typed: String,
    items: Vec<HintItem>,
}

/// Everything that differs between the main window and the float window. The float window shares
/// the document, renderer, tile cache and config; its view state is swapped in while it is handled.
struct View {
    window: Option<Arc<Window>>,
    surface: Option<Surface<Arc<Window>, Arc<Window>>>,
    zoom: f32,
    sx: f32,
    sy: f32,
    vp: (u32, u32),
    dpi: f32,
    cursor: (f64, f64),
    pending: HashSet<TileKey>,
    title_page: usize,
    /// Keep fitting the page (or region) to the window width until the user zooms.
    fit: bool,
    /// wl_surface pointer of the window (pinch events name their surface).
    sid: usize,
    /// Target region (page, rect in points) the float was opened on.
    region: Option<(usize, [f32; 4])>,
}

pub struct StartOpts {
    pub synctex: Option<(String, u32, u32)>,
    /// `--float`: the only window is a float window.
    pub float: bool,
    pub page: Option<u32>,
}

/// View state saved when a presentation starts, restored exactly when it ends.
struct PresentSaved {
    sx: f32,
    sy: f32,
    zoom: f32,
    book: bool,
    /// The window was already fullscreen: leave it so.
    was_fullscreen: bool,
}

/// Presentation mode: fullscreen, one page at fit-page, no statusbar.
struct Present {
    page: usize,
    saved: PresentSaved,
}

/// A mouse drag in the main window.
enum Drag {
    None,
    /// Selecting text; `moved` once the pointer left the click slop (a plain click follows links).
    Select { press: (f64, f64), moved: bool },
    /// Rubber-banding a snip rectangle (window pixels).
    Snip { from: (f64, f64), to: (f64, f64) },
}

/// The selection's anchors on `page`, in page points (kept so the selection can be recomputed
/// when the page's characters arrive).
struct SelPts {
    page: u32,
    from: (f32, f32),
    to: (f32, f32),
}

struct Placed {
    key: TileKey,
    x: i64,
    y: i64,
}

/// Config values already pushed into the running state.
struct Applied {
    recolor: Recolor,
    gap: f32,
    font: (String, f32),
    auto_index: AutoIndex,
    /// first-page-single and book-rtl as the layout was built.
    book: (bool, bool),
    /// Blur state last sent to Hyprland (the default, on, needs no call).
    blur: bool,
}

/// State of an open `:browse` picker.
struct Browse {
    dir: PathBuf,
    hidden: bool,
    sort: browse::Sort,
    recursive: bool,
    /// Generation of the current walk; results with another id are stale.
    gen: u64,
    /// Set to stop the running walk thread.
    cancel: Option<Arc<AtomicBool>>,
    searching: bool,
}

pub struct App {
    render: RenderHandle,
    layout: Layout,
    path: PathBuf,
    name: String,
    cfg: Config,
    applied: Applied,
    keymap: Keymap,
    keys: KeyState,
    mode: Mode,
    window: Option<Arc<Window>>,
    surface: Option<Surface<Arc<Window>, Arc<Window>>>,
    cache: TileCache,
    pending: HashSet<TileKey>,
    text: Option<TextRenderer>,
    bg: u32,
    mods: ModifiersState,
    cursor: (f64, f64),
    zoom: f32,
    dpi: f32,
    vp: (u32, u32),
    /// Scroll offset in points; `sx` only matters when the content is wider than the view.
    sx: f32,
    sy: f32,
    title_page: usize,
    message: Option<(String, bool)>,
    overlay: Overlay,
    hist: History,
    index: Index,
    help_rows: usize,
    index_rows: usize,
    links: HashMap<u32, Vec<LinkInfo>>,
    links_pending: HashSet<u32>,
    search: Option<Search>,
    search_id: u64,
    highlight: bool,
    pre_search_sy: f32,
    /// `:browse` state; only set while a Browse picker is open.
    browse: Option<Browse>,
    /// Last folder browsed this session.
    last_browse_dir: Option<PathBuf>,
    jumps: Jumplist,
    /// Set while an `open` is in flight: the new path, and the scroll to keep on reload.
    opening: Option<(PathBuf, Option<(u32, f32)>)>,
    /// The inotify watch for auto-reload, and the file it watches.
    watch: Option<(PathBuf, crate::watch::Watch)>,
    /// A change arrived while a reload was in flight: reload once more when it lands.
    reload_again: bool,
    /// Book mode: two-page spreads.
    book: bool,
    present: Option<Present>,
    /// A presentation just ended: re-apply this view when the window is back to its old size.
    unpresent: Option<(f32, f32, f32)>,
    /// STRATA_DEBUG only: write the next painted frame here.
    shot: Option<PathBuf>,
    proxy: EventLoopProxy<()>,
    worker_tx: Sender<(u64, Msg)>,
    worker_rx: Receiver<(u64, Msg)>,
    job: Option<(Job, JobKind)>,
    job_seq: u64,
    job_status: Option<String>,
    outline_items: Vec<Item>,
    auto_items: Vec<Item>,
    index_auto: Option<&'static str>,
    analysis: Option<Analysis>,
    pv: Option<Store>,
    pv_refs: HashMap<u32, Vec<Ref>>,
    /// Chemical names of this document (`chem.bin`) and their per-page hover rectangles.
    chem: Option<crate::chem::Store>,
    chem_refs: HashMap<u32, Vec<crate::chem::Occ>>,
    popup: Option<Popup>,
    popup_seq: u64,
    /// The reference under the mouse (page, index on page) and when its popup should open.
    hover: popup::HoverTimer,
    yank_pending: bool,
    db: Option<Db>,
    /// Cache key of the open document (the database key).
    key: Option<String>,
    info: SharedInfo,
    ext_rx: Receiver<Ext>,
    ext_tx: Sender<Ext>,
    /// After `m` (true) or `'` (false): the next key names the mark.
    mark_prompt: Option<bool>,
    /// A position to go to once the document in `opening` is loaded (global marks).
    open_goto: Option<(u32, f32)>,
    /// SyncTeX target rectangle (page, rect); stays until the next key.
    flash: Option<(u32, [f32; 4])>,
    /// A forward search to run once the window is up (`--synctex-forward` on a fresh start).
    start_synctex: Option<(String, u32, u32)>,
    /// Main window's wl_surface pointer.
    main_sid: usize,
    /// While a pinch / Ctrl+wheel zoom is moving no new tiles are requested (cached ones are scaled);
    /// they are requested when it pauses or ends.
    zoom_hold: bool,
    zoom_settle: Option<Instant>,
    /// Running pinch: the zoom it started from and whether it acts on the float window.
    pinch: Option<(f32, bool)>,
    /// The pinch-gesture thread; stopped and joined before winit drops the display.
    pinch_thread: Option<crate::pinch::Pinch>,
    float: Option<View>,
    float_fit: bool,
    float_target: Option<(usize, Option<[f32; 4]>)>,
    /// True while the float window's view is swapped in.
    in_float: bool,
    float_close: bool,
    float_placed: bool,
    /// The window is mapped, so blur can be applied.
    blur_ready: bool,
    /// The only window is a float window (`--float`).
    float_solo: bool,
    start_page: Option<u32>,
    wanted_main: Vec<TileKey>,
    wanted_float: Vec<TileKey>,
    profiles: Vec<config::Profile>,
    /// NERV palette, read at start-up and on config reload (only while `nerv-chrome` is on).
    palette: Option<crate::palette::Palette>,
    base: Config,
    profile_active: Option<String>,
    drag: Drag,
    sel: Option<Selection>,
    sel_pts: Option<SelPts>,
    /// Characters of the selection's page; dropped with the selection.
    sel_chars: Option<(u32, Vec<Ch>)>,
    sel_chars_pending: Option<u32>,
    sel_color: u8,
    /// The open document has highlights (so pages only query the database when it does).
    hl_any: bool,
    hl_cache: HashMap<u32, Vec<Highlight>>,
    /// `:snip` was typed: the next drag is a rectangle.
    snip_armed: bool,
    snip_id: u64,
    /// The armed or running snip is for OCR.
    snip_text: bool,
    /// The pin pane (right-hand split) and the tiles it wants.
    pin: Option<Pin>,
    wanted_pin: Vec<TileKey>,
}

#[derive(Clone, Debug)]
enum JobKind {
    WriteHighlights(PathBuf),
    Analyze,
    /// Background classification of every image (`--images-only`).
    Images,
    WriteIndex(PathBuf),
}

impl App {
    pub fn new(render: RenderHandle, sizes: Vec<(f32, f32)>, path: PathBuf, proxy: EventLoopProxy<()>, opts: StartOpts) -> Self {
        START.get_or_init(Instant::now);
        let cfg = Config::default();
        let (worker_tx, worker_rx) = channel();
        let (ext_tx, ext_rx) = channel();
        let info: SharedInfo = Default::default();
        ext::spawn_signals(ext_tx.clone(), proxy.clone());
        ext::spawn_dbus(ext_tx.clone(), proxy.clone(), info.clone());
        let db = Db::open(&db::db_path()).ok();
        let key = cache::key(&path).ok();
        if let (Some(d), Some(k)) = (&db, &key) {
            d.note_open(k, &path);
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut app = App {
            render,
            layout: Layout::new(sizes, cfg.page_gap),
            path,
            name,
            applied: Applied { recolor: cfg.effective_recolor(), gap: cfg.page_gap, font: (String::new(), 0.0), auto_index: cfg.auto_index, book: (cfg.first_page_single, cfg.book_rtl), blur: true },
            bg: premultiply(cfg.default_bg),
            cache: TileCache::new(cfg.cache_mb << 20),
            cfg,
            keymap: Keymap::with_defaults(),
            keys: KeyState::default(),
            mode: Mode::Normal,
            window: None,
            surface: None,
            pending: HashSet::new(),
            text: None,
            mods: ModifiersState::empty(),
            cursor: (0.0, 0.0),
            zoom: 1.0,
            dpi: 1.0,
            vp: (0, 0),
            sx: 0.0,
            sy: 0.0,
            title_page: usize::MAX,
            message: None,
            overlay: Overlay::None,
            hist: History::default(),
            index: Index::default(),
            help_rows: 20,
            index_rows: 20,
            links: HashMap::new(),
            links_pending: HashSet::new(),
            search: None,
            search_id: 0,
            highlight: false,
            pre_search_sy: 0.0,
            browse: None,
            last_browse_dir: None,
            jumps: Jumplist::default(),
            opening: None,
            watch: None,
            reload_again: false,
            book: false,
            present: None,
            unpresent: None,
            shot: None,
            proxy,
            worker_tx,
            worker_rx,
            job: None,
            job_seq: 0,
            job_status: None,
            outline_items: Vec::new(),
            auto_items: Vec::new(),
            index_auto: None,
            pv: None,
            pv_refs: HashMap::new(),
            chem: None,
            chem_refs: HashMap::new(),
            popup: None,
            popup_seq: 0,
            hover: popup::HoverTimer::default(),
            yank_pending: false,
            analysis: None,
            db,
            key,
            info,
            ext_rx,
            ext_tx,
            mark_prompt: None,
            open_goto: None,
            flash: None,
            start_synctex: opts.synctex,
            main_sid: 0,
            zoom_hold: false,
            zoom_settle: None,
            pinch: None,
            pinch_thread: None,
            float: None,
            float_fit: true,
            float_target: None,
            in_float: false,
            float_close: false,
            float_placed: false,
            blur_ready: false,
            float_solo: opts.float,
            start_page: opts.page,
            wanted_main: Vec::new(),
            wanted_float: Vec::new(),
            profiles: Vec::new(),
            palette: None,
            base: Config::default(),
            profile_active: None,
            drag: Drag::None,
            sel: None,
            sel_pts: None,
            sel_chars: None,
            sel_chars_pending: None,
            sel_color: 0,
            hl_any: false,
            hl_cache: HashMap::new(),
            snip_armed: false,
            snip_id: 0,
            snip_text: false,
            pin: None,
            wanted_pin: Vec::new(),
        };
        app.load_hl_flag();
        app.load_config();
        app.sync_info();
        app
    }

    // ---- config -------------------------------------------------------------------------

    fn load_config(&mut self) {
        self.cfg = Config::default();
        self.palette = None;
        self.profiles.clear();
        self.keymap = Keymap::with_defaults();
        let path = config::config_path();
        let mut errors = Vec::new();
        if path.exists() {
            let mut items = Vec::new();
            config::read(&path, 0, &mut items, &mut errors);
            for (file, line, w) in items {
                let r = match w[0].as_str() {
                    "set" | "map" | "unmap" => keys::parse_words(&w[0], &w[1..]).and_then(|c| self.apply_setting(c)),
                    "profile" => match w.as_slice() {
                        [_, name, opt, val] => {
                            let mut probe = self.cfg.clone();
                            probe.set(opt, val).map(|_| match self.profiles.iter_mut().find(|p| &p.name == name) {
                                Some(p) => p.opts.push((opt.clone(), val.clone())),
                                None => self.profiles.push(config::Profile { name: name.clone(), opts: vec![(opt.clone(), val.clone())] }),
                            })
                        }
                        _ => Err("profile: expected NAME OPTION VALUE".into()),
                    },
                    other => Err(format!("unknown directive: {other}")),
                };
                if let Err(e) = r {
                    errors.push(format!("{file}:{line}: {e}"));
                }
            }
        }
        if self.cfg.nerv_chrome {
            self.palette = crate::palette::load();
        }
        if self.profiles.is_empty() {
            self.profiles = config::builtin_profiles(self.palette.as_ref());
        }
        self.base = self.cfg.clone();
        let saved = self.profile_active.clone().or_else(|| self.db.as_ref().and_then(|d| d.kv("profile")));
        match saved.filter(|n| self.profiles.iter().any(|p| &p.name == n)) {
            Some(n) => self.apply_profile(&n, false),
            None => self.apply_config(),
        }
        if let Some(first) = errors.first() {
            let more = if errors.len() > 1 { format!(" (+{} more)", errors.len() - 1) } else { String::new() };
            self.err(format!("{first}{more}"));
        }
    }

    /// `set`, `map` and `unmap` — shared by the config file and the `:` line.
    fn apply_setting(&mut self, c: Command) -> Result<(), String> {
        match c {
            Command::Set(name, Some(v)) => self.cfg.set(&name, &v),
            Command::Set(name, None) => match self.cfg.get(&name) {
                Some(v) => {
                    self.msg(format!("{name} = {v}"));
                    Ok(())
                }
                None => Err(format!("unknown option: {name}")),
            },
            Command::Map(mode, keys, cmd) => self.keymap.bind(mode, &keys, &cmd),
            Command::Unmap(mode, keys) => {
                if self.keymap.unbind(mode, &keys) { Ok(()) } else { Err(format!("no such mapping: {keys}")) }
            }
            _ => Err("not a setting".into()),
        }
    }

    /// Push changed options into the running state.
    fn apply_config(&mut self) {
        crate::ui::set_theme(crate::ui::Theme::resolve(self.cfg.nerv_chrome, self.palette.as_ref()));
        self.bg = premultiply(self.cfg.default_bg);
        self.cache.set_cap(self.cfg.cache_mb << 20);
        let rc = self.cfg.effective_recolor();
        if rc != self.applied.recolor {
            self.applied.recolor = rc;
            self.invalidate(true);
        }
        if (self.cfg.page_gap - self.applied.gap).abs() > f32::EPSILON {
            self.applied.gap = self.cfg.page_gap;
            let cur = self.current_page();
            self.layout = self.make_layout(self.layout.sizes().to_vec());
            self.goto_page(cur);
        }
        if self.book && self.applied.book != (self.cfg.first_page_single, self.cfg.book_rtl) {
            let p = self.rebuild_layout();
            self.goto_page(p);
            self.invalidate(false);
        }
        let font = (self.cfg.font.clone(), self.cfg.font_size * self.dpi);
        if font != self.applied.font {
            if font.0 != self.applied.font.0 || self.text.is_none() {
                match TextRenderer::load(&font.0, font.1) {
                    Ok(t) => self.text = Some(t),
                    Err(e) => self.err(e),
                }
            } else if let Some(t) = &mut self.text {
                t.set_px(font.1);
            }
            self.applied.font = font;
        }
        if self.cfg.auto_index != self.applied.auto_index {
            self.applied.auto_index = self.cfg.auto_index;
            self.refresh_index();
        }
        self.sync_blur();
        self.sync_watch();
        self.clamp_scroll();
        self.redraw();
    }

    /// Send `window-blur` to Hyprland once the window is mapped, and only when it changed.
    fn sync_blur(&mut self) {
        if !self.blur_ready {
            return;
        }
        if let Some(on) = crate::hypr::blur_change(self.applied.blur, self.cfg.window_blur) {
            self.applied.blur = on;
            crate::hypr::set_blur(on);
        }
    }

    // ---- analysis -----------------------------------------------------------------------

    /// Pick the real outline or the generated one according to `auto-index`.
    fn refresh_index(&mut self) {
        let auto = !self.auto_items.is_empty()
            && match self.cfg.auto_index {
                AutoIndex::Off => false,
                AutoIndex::Always => true,
                AutoIndex::Auto => self.outline_items.is_empty(),
            };
        let from_contents = self.analysis.as_ref().is_some_and(|a| a.index_source == cache::IndexSource::Contents);
        self.index_auto = auto.then_some(if from_contents { "contents" } else { "auto" });
        self.index = Index::new(if auto { self.auto_items.clone() } else { self.outline_items.clone() });
    }

    fn cancel_job(&mut self) {
        self.job = None; // Drop kills the process group
        self.job_status = None;
    }

    /// Use the cached analysis if valid, otherwise run the niced child. `force_ocr` / `recompute` skip the cache.
    fn start_analysis(&mut self, force_ocr: bool, mut recompute: bool) {
        self.cancel_job();
        let Ok(dir) = cache::dir_for(&self.path) else { return };
        let chem_tools = self.chem_tools();
        if !force_ocr && !recompute {
            if let Some(a) = cache::load(&dir) {
                let need_previews = self.cfg.previews && !a.previews.done && self.cfg.auto_analyze;
                let need_chem = chem_tools.is_some() && a.chem.version != crate::chem::VERSION && self.cfg.auto_analyze;
                self.apply_analysis(a, &dir);
                if !need_previews && !need_chem {
                    self.maybe_start_images();
                    return;
                }
                recompute = true; // cached before previews were wanted: one more pass
            }
        }
        if !self.cfg.auto_analyze && !force_ocr && !recompute {
            return;
        }
        let file = self.path.display().to_string();
        let cap = self.cfg.cache_max_mb.to_string();
        let mut args = vec!["--analyze", file.as_str(), "--cache-max-mb", cap.as_str()];
        if force_ocr {
            args.push("--ocr");
        } else if !self.cfg.auto_ocr {
            args.push("--no-ocr");
        }
        if recompute {
            args.push("--force");
        }
        if !self.cfg.previews {
            args.push("--no-previews");
        }
        let jar = chem_tools.as_ref().map(|t| t.jar.display().to_string()).unwrap_or_default();
        if chem_tools.is_some() {
            args.extend(["--chem", "--opsin-jar", jar.as_str()]);
        }
        self.spawn_job(&args, JobKind::Analyze);
    }

    /// Whether the persisted image map still lacks a finished whole-document pass that smart recoloring wants.
    fn need_images(&self) -> bool {
        self.cfg.auto_analyze && self.cfg.effective_recolor().wants_class() && !self.render.images.lock().map_or(true, |m| m.is_complete())
    }

    /// Start the niced image classification child when it is wanted and nothing else is running.
    fn maybe_start_images(&mut self) {
        if self.job.is_some() || self.opening.is_some() || !self.need_images() {
            return;
        }
        let file = self.path.display().to_string();
        let cap = self.cfg.cache_max_mb.to_string();
        self.spawn_job(&["--analyze", file.as_str(), "--images-only", "--cache-max-mb", cap.as_str()], JobKind::Images);
    }

    fn spawn_job(&mut self, args: &[&str], kind: JobKind) {
        self.job_seq += 1;
        match Job::spawn(self.job_seq, args, self.worker_tx.clone(), self.proxy.clone()) {
            Ok(j) => {
                self.job = Some((j, kind));
                self.job_status = Some("starting analysis...".into());
            }
            Err(e) => self.err(format!("cannot start analysis: {e}")),
        }
    }

    fn apply_analysis(&mut self, a: Analysis, dir: &std::path::Path) {
        self.auto_items = a
            .index
            .iter()
            .map(|e| Item {
                title: e.title.clone(),
                depth: e.level as u32 - 1,
                page: Some(e.page),
                y: Some(e.y),
                uri: None,
                has_children: false,
            })
            .collect();
        // children flags from depth ordering
        for i in 0..self.auto_items.len().saturating_sub(1) {
            self.auto_items[i].has_children = self.auto_items[i + 1].depth > self.auto_items[i].depth;
        }
        let ocr = cache::ocr_path(dir);
        let src = (a.ocr == OcrState::Done && ocr.exists()).then_some(ocr);
        let _ = self.render.req_tx.send(Cmd::TextSource(src));
        if let OcrState::Failed(e) = &a.ocr {
            self.err(format!("OCR: {e}"));
        }
        self.pv = if self.cfg.previews && a.previews.done { Store::open(dir) } else { None };
        self.pv_refs.clear();
        self.load_chem(dir, &a);
        self.popup = None;
        self.hover.cancel();
        self.analysis = Some(a);
        self.refresh_index();
    }

    fn on_worker(&mut self, id: u64, m: Msg) {
        if self.job.as_ref().map(|j| j.0.id) != Some(id) {
            return; // from a cancelled job
        }
        match m {
            Msg::Progress(d, t) => {
                let what = if matches!(self.job.as_ref().map(|j| &j.1), Some(JobKind::Images)) { "classifying images" } else { "analysing" };
                self.job_status = Some(format!("{what} {d}/{t}"));
            }
            Msg::Status(s) => self.job_status = Some(s),
            Msg::Error(e) => self.err(e),
            Msg::Done => {
                let kind = self.job.as_ref().map(|j| j.1.clone());
                self.job_status = None;
                match kind {
                    Some(JobKind::WriteIndex(dst) | JobKind::WriteHighlights(dst)) => self.msg(format!("Wrote {}", dst.display())),
                    Some(JobKind::Images) => {
                        // merge what the child found; entries the viewer met meanwhile and overrides stay
                        if let Ok(mut m) = self.render.images.lock() {
                            if let Err(e) = m.sync() {
                                eprintln!("strata: cannot reload image decisions: {e}");
                            }
                        }
                    }
                    _ => {
                        if let Ok(dir) = cache::dir_for(&self.path) {
                            if let Some(a) = cache::load(&dir) {
                                let ocr_done = a.ocr == OcrState::Done;
                                self.apply_analysis(a, &dir);
                                if ocr_done && self.message.is_none() {
                                    self.msg("OCR complete; search uses the OCR text".into());
                                }
                            }
                        }
                    }
                }
            }
            Msg::Exited => {
                let was_analysis = matches!(self.job.as_ref().map(|j| &j.1), Some(JobKind::Analyze));
                if let Some(j) = self.job.as_mut() {
                    j.0.mark_exited();
                }
                self.job = None;
                self.job_status = None;
                if was_analysis {
                    self.maybe_start_images();
                }
            }
        }
    }

    fn msg(&mut self, s: String) {
        self.message = Some((s, false));
    }

    fn err(&mut self, s: String) {
        self.message = Some((s, true));
    }

    // ---- view math ----------------------------------------------------------------------

    fn scale_key(&self) -> u32 {
        ((self.zoom * self.dpi * 1000.0).round() as u32).max(1)
    }

    fn scale(&self) -> f32 {
        self.scale_key() as f32 / 1000.0
    }

    fn bar_h(&self) -> i32 {
        match (&self.text, self.cfg.statusbar && !self.in_float && !self.float_solo && self.present.is_none()) {
            (Some(t), true) => statusbar::height(t),
            _ => 0,
        }
    }

    fn doc_h(&self) -> u32 {
        (self.vp.1 as i32 - self.bar_h()).max(1) as u32
    }

    fn vp_pt(&self) -> (f32, f32) {
        let s = self.scale();
        (self.vp.0 as f32 / s, self.doc_h() as f32 / s)
    }

    /// Left edge of the view in content coordinates (centered when content is narrower).
    fn x0(&self) -> f32 {
        let vw = self.vp_pt().0;
        let mw = self.layout.max_w;
        if mw <= vw { -(vw - mw) / 2.0 } else { self.sx.clamp(0.0, mw - vw) }
    }

    fn make_layout(&self, sizes: Vec<(f32, f32)>) -> Layout {
        if self.book {
            Layout::book(sizes, self.cfg.page_gap, Book { first_single: self.cfg.first_page_single, rtl: self.cfg.book_rtl })
        } else {
            Layout::new(sizes, self.cfg.page_gap)
        }
    }

    /// Switch between single pages and spreads, keeping the page in view and fitting its width.
    fn set_book(&mut self, on: bool) {
        self.book = on;
        let page = self.rebuild_layout();
        self.exec_fit_width(page);
        self.invalidate(true);
        self.msg(if on { "Book mode".into() } else { "Single pages".into() });
    }

    /// Lay the pages out again (book mode or its options changed); returns the page that stays in view.
    fn rebuild_layout(&mut self) -> usize {
        self.applied.book = (self.cfg.first_page_single, self.cfg.book_rtl);
        let (page, y) = self.view_pos();
        let page = (page as usize).min(self.layout.len().saturating_sub(1));
        self.layout = self.make_layout(self.layout.sizes().to_vec());
        self.sy = self.layout.top(page) + y;
        self.clamp_scroll();
        page
    }

    fn exec_fit_width(&mut self, p: usize) {
        self.set_zoom(self.vp.0 as f32 / self.layout.row_size(p).0 / self.dpi);
        self.goto_page(p);
        self.sx = self.layout.row_span(p).0;
        self.clamp_scroll();
    }

    fn clamp_scroll(&mut self) {
        if self.present.is_some() {
            return self.pin_present();
        }
        let (vw, vh) = self.vp_pt();
        self.sy = self.sy.clamp(0.0, (self.layout.total_h - vh).max(0.0));
        self.sx = self.sx.clamp(0.0, (self.layout.max_w - vw).max(0.0));
    }

    // ---- persistence --------------------------------------------------------------------

    fn sync_info(&self) {
        if let Ok(mut i) = self.info.lock() {
            i.filename = self.path.to_string_lossy().into_owned();
            i.pages = self.layout.len() as u32;
            i.page = self.current_page() as u32 + 1;
        }
    }

    /// (page, offset below the page top) of the top of the view.
    fn view_pos(&self) -> (u32, f32) {
        let p = self.layout.page_at(self.sy);
        (p as u32, self.sy - self.layout.top(p))
    }

    fn scroll_for(&self, page: u32, y: f32) -> f32 {
        self.layout.top((page as usize).min(self.layout.len() - 1)) + y
    }

    fn goto_saved(&mut self, page: u32, y: f32) {
        self.jumps.push(self.sy);
        self.sy = self.scroll_for(page, y);
        self.clamp_scroll();
    }

    /// Write the position and jumplist; called on close, focus loss, `open`, signals and exit.
    /// Stop helper threads that use winit's wl_display; call before the event loop is dropped.
    pub fn shutdown(&mut self) {
        if let Some(mut p) = self.pinch_thread.take() {
            p.stop();
        }
        self.watch = None;
    }

    pub fn save_state(&self) {
        if let Ok(mut m) = self.render.images.lock() {
            if m.is_dirty() {
                let _ = m.sync();
            }
        }
        let (Some(db), Some(key)) = (&self.db, &self.key) else { return };
        if self.opening.is_some() || self.window.is_none() || self.float_solo {
            return;
        }
        let (page, y, x, zoom) = match &self.present {
            // mid-presentation: store the view the presentation started from, not the fitted slide
            Some(pr) => {
                let p = self.layout.page_at(pr.saved.sy);
                (p as u32, pr.saved.sy - self.layout.top(p), pr.saved.sx, pr.saved.zoom)
            }
            None => {
                let (page, y) = self.view_pos();
                (page, y, self.sx, self.zoom)
            }
        };
        db.save_pos(key, &self.path, &db::Pos { page, y, x, zoom, recolor: Some(self.cfg.recolor.enabled) });
        let (pos, list) = self.jumps.saved();
        db.save_jumps(key, pos, list);
    }

    /// Restore the saved view of the current document. Returns whether a position was applied.
    fn restore_state(&mut self) -> bool {
        let (Some(db), Some(key)) = (&self.db, &self.key) else { return false };
        if let Some((pos, list)) = db.load_jumps(key) {
            self.jumps = Jumplist::from_saved(pos, list);
        }
        if !self.cfg.restore_position {
            return false;
        }
        let Some(p) = db.load_pos(key, &self.path) else { return false };
        if let Some(r) = p.recolor {
            if r != self.cfg.recolor.enabled {
                self.cfg.recolor.enabled = r;
                self.apply_config();
            }
        }
        self.zoom = p.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.sx = p.x;
        self.sy = self.scroll_for(p.page, p.y);
        self.clamp_scroll();
        self.invalidate(false);
        true
    }

    fn refresh_key(&mut self) {
        self.key = cache::key(&self.path).ok();
        if let (Some(d), Some(k)) = (&self.db, &self.key) {
            d.note_open(k, &self.path);
        }
        self.clear_selection();
        self.load_hl_flag();
    }

    fn load_hl_flag(&mut self) {
        self.hl_cache.clear();
        self.hl_any = matches!((&self.db, &self.key), (Some(d), Some(k)) if d.highlight_count(k) > 0);
    }

    fn set_mark(&mut self, c: char) {
        let (Some(db), Some(key)) = (&self.db, self.key.clone()) else { return self.err("No state database".into()) };
        let (page, y) = self.view_pos();
        if c.is_ascii_uppercase() {
            db.set_gmark(c, &key, &self.path, page, y);
        } else {
            db.set_mark(&key, c, page, y);
        }
        self.msg(format!("Mark {c} set"));
    }

    fn jump_mark(&mut self, c: char, el: &ActiveEventLoop) {
        let Some(db) = &self.db else { return self.err("No state database".into()) };
        if c.is_ascii_uppercase() {
            match db.gmark(c) {
                Some((key, _, page, y)) if self.key.as_deref() == Some(&key) => self.goto_saved(page, y),
                Some((_, path, page, y)) => {
                    self.open_goto = Some((page, y));
                    self.exec(Command::Open(path.to_string_lossy().into_owned()), None, el);
                }
                None => self.err(format!("Mark {c} not set")),
            }
        } else {
            match self.key.as_ref().and_then(|k| db.mark(k, c)) {
                Some((page, y)) => self.goto_saved(page, y),
                None => self.err(format!("Mark {c} not set")),
            }
        }
    }

    fn bookmark_here(&mut self, name: String) {
        let (Some(db), Some(key)) = (&self.db, &self.key) else { return self.err("No state database".into()) };
        let (page, y) = self.view_pos();
        db.set_bookmark(key, &name, page, y);
        self.msg(format!("Bookmark '{name}' set on page {}", page + 1));
    }

    fn open_blist(&mut self) {
        let items: Vec<PickItem> = match (&self.db, &self.key) {
            (Some(db), Some(key)) => db.bookmarks(key).into_iter().map(|(n, p, _)| PickItem { label: n.clone(), detail: String::new(), right: format!("p.{}", p + 1), act: Act::Bookmark(n), group: Group::Plain, bonus: 0 }).collect(),
            _ => Vec::new(),
        };
        self.overlay = Overlay::Pick(Pick::new(PickKind::Bookmarks, "Bookmarks", items));
    }

    fn run_act(&mut self, a: Act, el: &ActiveEventLoop) {
        match a {
            Act::Bookmark(n) => self.exec(Command::Bjump(n), None, el),
            Act::Highlight(_, page, y) => {
                self.jumps.push(self.sy);
                self.goto_page_y(page as usize, Some(y));
            }
            Act::Open(path) => self.exec(Command::Open(path), None, el),
            Act::OpenPath(p) => self.open_file(p),
            Act::Browse(d) => self.browse_show(d, None, false),
            Act::Nothing => {}
            Act::Goto(page, y) => {
                self.jumps.push(self.sy);
                self.goto_page_y(page as usize, Some(y));
            }
            Act::Command { name, needs_args } => {
                if needs_args {
                    let mut bar = InputBar::new(':');
                    for c in format!("{name} ").chars() {
                        bar.insert(c);
                    }
                    self.overlay = Overlay::Input(bar);
                } else {
                    match keys::parse(name) {
                        Ok(c) => self.exec(c, None, el),
                        Err(e) => self.err(e),
                    }
                }
            }
        }
    }

    /// The command palette: every item list is built here and dropped with the overlay.
    /// Apply a look profile: options it does not set (but another profile does) return to the base config.
    fn apply_profile(&mut self, name: &str, save: bool) {
        let Some(errs) = config::apply_profile(&self.profiles, name, &self.base, &mut self.cfg) else { return self.err(format!("No profile '{name}'")) };
        self.profile_active = Some(name.to_string());
        if save {
            if let Some(db) = &self.db {
                db.set_kv("profile", name);
            }
        }
        self.apply_config();
        match errs.first() {
            Some(e) => self.err(format!("profile {name}: {e}")),
            None if save => self.msg(format!("Profile: {name}")),
            None => {}
        }
        self.redraw_all();
    }

    fn cycle_profile(&mut self) {
        let cur = self.profile_active.clone().unwrap_or_else(|| "normal".into());
        let i = self.profiles.iter().position(|p| p.name == cur).map_or(0, |i| i + 1);
        let next = self.profiles[i % self.profiles.len()].name.clone();
        self.apply_profile(&next, true);
    }

    fn redraw_all(&self) {
        self.redraw();
        if let Some(w) = self.float.as_ref().and_then(|f| f.window.as_ref()) {
            w.request_redraw();
        }
    }

    // ---- float window -------------------------------------------------------------------

    fn swap_view(&mut self, v: &mut View) {
        std::mem::swap(&mut self.window, &mut v.window);
        std::mem::swap(&mut self.surface, &mut v.surface);
        std::mem::swap(&mut self.zoom, &mut v.zoom);
        std::mem::swap(&mut self.sx, &mut v.sx);
        std::mem::swap(&mut self.sy, &mut v.sy);
        std::mem::swap(&mut self.vp, &mut v.vp);
        std::mem::swap(&mut self.dpi, &mut v.dpi);
        std::mem::swap(&mut self.cursor, &mut v.cursor);
        std::mem::swap(&mut self.pending, &mut v.pending);
        std::mem::swap(&mut self.title_page, &mut v.title_page);
    }

    /// Run `f` with the float window's view in place of the main one. Overlays, popups and the
    /// statusbar belong to the main window and are parked meanwhile.
    fn in_float_view<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> Option<R> {
        let mut v = self.float.take()?;
        self.swap_view(&mut v);
        let (overlay, popup, mode) = (std::mem::replace(&mut self.overlay, Overlay::None), self.popup.take(), self.mode);
        let (fit, region) = (v.fit, v.region);
        self.mode = Mode::Normal;
        self.in_float = true;
        self.float_fit = fit;
        let r = f(self);
        self.in_float = false;
        let (fit, region) = (self.float_fit, region);
        self.overlay = overlay;
        self.popup = popup;
        self.mode = mode;
        self.swap_view(&mut v);
        v.fit = fit;
        v.region = region;
        self.float = Some(v);
        Some(r)
    }

    /// Fit the page (or the region the float was opened on) to the window width.
    fn float_refit(&mut self) {
        let Some((p, region)) = self.float_target else { return };
        let (vw, _) = (self.vp.0 as f32, self.vp.1 as f32);
        match region {
            None => {
                self.zoom = (vw / self.layout.size(p).0 / self.dpi).clamp(MIN_ZOOM, MAX_ZOOM);
                self.sy = self.layout.top(p);
                self.sx = self.layout.left(p); // the page may be narrower than the widest one: start at its own edge
            }
            Some(r) => {
                let w = (r[2] - r[0]).max(40.0) + 16.0;
                self.zoom = (vw / w / self.dpi).clamp(MIN_ZOOM, 6.0);
                self.sy = self.layout.top(p) + r[1] - 8.0;
                self.sx = self.layout.left(p) + r[0] - 8.0;
            }
        }
        self.clamp_scroll();
    }

    fn open_float(&mut self, el: &ActiveEventLoop) {
        if self.float.is_some() {
            return self.close_float();
        }
        if self.float_solo {
            return;
        }
        let region = self.popup.as_ref().and_then(|p| self.pv.as_ref().and_then(|pv| pv.targets.get(p.target as usize))).map(|t| (t.page as usize, t.rect));
        let page = region.map_or_else(|| self.current_page(), |r| r.0);
        let attrs = Window::default_attributes()
            .with_title("strata-float")
            .with_transparent(true)
            .with_inner_size(LogicalSize::new(self.cfg.float_width as f64, self.cfg.float_height as f64))
            .with_name("strata-float", "strata-float");
        let Ok(window) = el.create_window(attrs) else { return self.err("Cannot create the float window".into()) };
        let window = Arc::new(window);
        let Ok(ctx) = Context::new(window.clone()) else { return };
        let Ok(surface) = Surface::new(&ctx, window.clone()) else { return };
        let sz = window.inner_size();
        let mut v = View {
            window: Some(window.clone()),
            surface: Some(surface),
            zoom: 1.0,
            sx: 0.0,
            sy: 0.0,
            vp: (sz.width, sz.height),
            dpi: window.scale_factor() as f32,
            cursor: (0.0, 0.0),
            pending: HashSet::new(),
            title_page: usize::MAX,
            sid: surface_id(&*window),
            fit: true,
            region,
        };
        v.region = region;
        self.float = Some(v);
        self.float_target = Some((page, region.map(|r| r.1)));
        self.float_placed = false;
        self.in_float_view(|a| a.float_refit());
        window.request_redraw();
    }

    fn close_float(&mut self) {
        self.float = None; // drops the window
        self.float_target = None;
        self.wanted_float.clear();
        self.sync_wanted();
        self.cache.retain_scales(&[self.scale_key()]);
        unsafe { libc::malloc_trim(0) };
        self.redraw();
    }

    fn sync_wanted(&self) {
        let mut w = self.wanted_main.clone();
        w.extend(self.wanted_float.iter().copied());
        w.extend(self.wanted_pin.iter().copied());
        *self.render.wanted.lock().unwrap() = w;
    }

    fn float_scale_key(&self) -> Option<u32> {
        self.float.as_ref().map(|f| ((f.zoom * f.dpi * 1000.0).round() as u32).max(1))
    }

    /// Make the float window floating, pinned, sized and placed through Hyprland (once, after it is mapped).
    fn place_float(&mut self) {
        if self.float_placed {
            return;
        }
        self.float_placed = true;
        let (w, h, pos) = (self.cfg.float_width, self.cfg.float_height, self.cfg.float_position.clone());
        std::thread::Builder::new().name("hypr".into()).stack_size(128 << 10).spawn(move || crate::hypr::place_float("strata-float", w, h, &pos)).ok();
    }

    fn float_event(&mut self, el: &ActiveEventLoop, ev: WindowEvent) {
        match ev {
            WindowEvent::CloseRequested => self.close_float(),
            WindowEvent::RedrawRequested => {
                self.in_float_view(|a| a.paint());
                self.place_float();
            }
            WindowEvent::Resized(sz) => {
                self.in_float_view(|a| {
                    a.vp = (sz.width, sz.height);
                    if a.float_fit {
                        a.float_refit();
                    }
                    a.redraw();
                });
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.in_float_view(|a| {
                    a.dpi = scale_factor as f32;
                    if a.float_fit {
                        a.float_refit();
                    }
                    a.redraw();
                });
            }
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                if let Some((token, _)) = key_input(&event, &self.mods) {
                    self.in_float_view(|a| a.float_key(token, el));
                    if self.float_close {
                        self.float_close = false;
                        self.close_float();
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = self.wheel_notches(delta, 1.0);
                let ctrl = self.mods.control_key();
                self.in_float_view(|a| {
                    if ctrl {
                        a.float_fit_off();
                        a.pinch_zoom(a.zoom * a.wheel_zoom_factor().powf(dy));
                    } else {
                        let k = a.cfg.wheel_step * a.dpi;
                        a.scroll_by(-dx * k, -dy * k);
                    }
                    a.redraw();
                });
            }
            _ => {}
        }
    }

    /// Wheel delta in notches: line deltas as-is, touchpad pixels scaled by `touchpad-scroll-factor`.
    fn wheel_notches(&self, d: MouseScrollDelta, dpi: f32) -> (f32, f32) {
        match d {
            MouseScrollDelta::LineDelta(x, y) => (x, y),
            MouseScrollDelta::PixelDelta(p) => {
                let k = self.cfg.touchpad_scroll_factor / (self.cfg.wheel_step * dpi);
                (p.x as f32 * k, p.y as f32 * k)
            }
        }
    }

    fn wheel_zoom_factor(&self) -> f32 {
        let s = if self.cfg.wheel_zoom_step > 0.0 { self.cfg.wheel_zoom_step } else { self.cfg.zoom_step };
        1.0 + s / 100.0
    }

    fn float_fit_off(&mut self) {
        self.float_fit = false;
    }

    /// Keys in the float window: scrolling, zoom and paging only; `q`/Esc close just this window.
    fn float_key(&mut self, token: String, el: &ActiveEventLoop) {
        if token == "<Esc>" {
            self.float_close = true;
            return;
        }
        if let Some((cmd, count)) = self.keys.feed(&self.keymap, Mode::Normal, &token) {
            match cmd {
                Command::Quit => self.float_close = true,
                Command::ScrollDown | Command::ScrollUp | Command::ScrollLeft | Command::ScrollRight | Command::HalfPageDown | Command::HalfPageUp | Command::NextPage | Command::PrevPage | Command::FirstPage | Command::LastPage => self.exec(cmd, count, el),
                Command::ZoomIn | Command::ZoomOut | Command::ZoomReset | Command::Zoom(_) | Command::FitPage => {
                    self.float_fit_off();
                    self.exec(cmd, count, el);
                }
                Command::FitWidth => {
                    self.float_fit = true;
                    self.float_refit();
                }
                _ => {}
            }
        }
        self.keys.clear();
        self.redraw();
    }

    fn open_palette(&mut self) {
        let mut items: Vec<PickItem> = Vec::new();
        let map = self.analysis.as_ref().map(|a| &a.page_map);
        for &(name, args, desc) in keys::COMMANDS {
            if matches!(name, "mark-prompt" | "jump-mark-prompt" | "palette") {
                continue;
            }
            let key = self.keymap.bindings.iter().find(|b| b.mode == Mode::Normal && b.text.split_whitespace().next() == Some(name)).map(|b| b.keys.clone());
            let needs_args = args.split_whitespace().any(|w| !w.starts_with('['));
            let label = if args.is_empty() { name.to_string() } else { format!("{name} {args}") };
            items.push(PickItem { label, detail: desc.to_string(), right: key.unwrap_or_default(), act: Act::Command { name, needs_args }, group: Group::Command, bonus: 0 });
        }
        for it in &self.index.items {
            if let (Some(p), y) = (it.page, it.y) {
                items.push(PickItem { label: it.title.clone(), detail: String::new(), right: format!("p.{}", pages::label(map, p)), act: Act::Goto(p, y.unwrap_or(0.0)), group: Group::Index, bonus: 0 });
            }
        }
        if let (Some(db), Some(key)) = (&self.db, &self.key) {
            for (n, p, y) in db.bookmarks(key) {
                items.push(PickItem { label: n.clone(), detail: String::new(), right: format!("p.{}", pages::label(map, p)), act: Act::Bookmark(n), group: Group::Bookmark, bonus: 0 });
                let _ = y;
            }
        }
        if let Some(pv) = &self.pv {
            for t in pv.targets.iter().filter(|t| t.kind != Kind::Link) {
                items.push(PickItem { label: format!("{} {}", t.kind.name(), t.label), detail: t.text.clone(), right: format!("p.{}", pages::label(map, t.page)), act: Act::Goto(t.page, t.rect[1]), group: Group::Preview, bonus: 0 });
            }
        }
        if let Some(db) = &self.db {
            for (i, (p, t)) in db.recent(30).into_iter().enumerate() {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let dir = p.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
                items.push(PickItem { label: name, detail: dir, right: ago(t), act: Act::Open(p.to_string_lossy().into_owned()), group: Group::Recent, bonus: (15 - i as i32).max(0) });
            }
        }
        self.overlay = Overlay::Pick(Pick::new(PickKind::Palette, "Palette", items));
    }

    // ---- file browser -------------------------------------------------------------------

    fn home_dir() -> PathBuf {
        std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
    }

    fn browse_stop(&mut self) {
        if let Some(c) = self.browse.as_ref().and_then(|b| b.cancel.as_ref()) {
            c.store(true, Ordering::Relaxed);
        }
    }

    /// Close the browser's state (the picker itself is dropped by the caller).
    fn browse_close(&mut self) {
        self.browse_stop();
        self.browse = None;
    }

    fn open_browse(&mut self, arg: Option<String>) {
        let home = Self::home_dir();
        let doc_dir = self.path.parent().map(PathBuf::from).filter(|p| !p.as_os_str().is_empty());
        let base = doc_dir.clone().unwrap_or_else(|| home.clone());
        let study = home.join("Study");
        let dir = match arg {
            Some(a) => browse::resolve_dir(&a, &base, &home),
            None => self.last_browse_dir.clone().or(doc_dir).or_else(|| study.is_dir().then_some(study)).unwrap_or(home),
        };
        self.browse_close();
        self.browse = Some(Browse { dir: dir.clone(), hidden: self.cfg.browse_hidden, sort: self.cfg.browse_sort, recursive: false, gen: 0, cancel: None, searching: false });
        self.browse_show(dir, None, false);
    }

    fn browse_title(&self) -> String {
        let Some(b) = &self.browse else { return "Browse".into() };
        let mut t = format!("Browse {}", browse::tilde(&b.dir, &Self::home_dir()));
        if b.recursive {
            t.push_str(if b.searching { "  [all subfolders: searching...]" } else { "  [all subfolders]" });
        }
        t.push_str(&format!("  [{}{}]", b.sort.name(), if b.hidden { ", hidden" } else { "" }));
        t
    }

    /// List `dir` into the picker (creating it when none is open). On an unreadable folder the
    /// current view stays and the error is shown; with no picker yet a single error row is shown.
    fn browse_show(&mut self, dir: PathBuf, select: Option<PathBuf>, keep_query: bool) {
        let Some(b) = self.browse.as_mut() else { return };
        if let Some(c) = b.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        b.gen += 1;
        let (hidden, sort) = (b.hidden, b.sort);
        let recent: Vec<PathBuf> = if sort == browse::Sort::Recent { self.db.as_ref().map(|d| d.recent(200).into_iter().map(|(p, _)| p).collect()).unwrap_or_default() } else { Vec::new() };
        let had_pick = matches!(&self.overlay, Overlay::Pick(p) if p.kind == PickKind::Browse);
        let items = match browse::list_dir(&dir, hidden, sort, &recent) {
            Ok(v) => {
                if v.is_empty() {
                    vec![PickItem { label: "(empty)".into(), detail: String::new(), right: String::new(), act: Act::Nothing, group: Group::Plain, bonus: 0 }]
                } else {
                    v.into_iter().map(|e| browse_item(e)).collect()
                }
            }
            Err(e) => {
                if had_pick {
                    self.err(e);
                    return;
                }
                vec![PickItem { label: e, detail: String::new(), right: String::new(), act: Act::Nothing, group: Group::Plain, bonus: 0 }]
            }
        };
        if let Some(b) = self.browse.as_mut() {
            b.dir = dir.clone();
            b.recursive = false;
            b.searching = false;
        }
        self.last_browse_dir = Some(dir);
        let title = self.browse_title();
        match &mut self.overlay {
            Overlay::Pick(p) if p.kind == PickKind::Browse => {
                if !keep_query {
                    p.query.clear();
                }
                p.title = title;
                p.set_items(items);
                if let Some(s) = select {
                    p.select_where(|it| matches!(&it.act, Act::Browse(d) if *d == s));
                }
            }
            _ => self.overlay = Overlay::Pick(Pick::new(PickKind::Browse, title, items)),
        }
    }

    /// Start or stop the recursive search of the current folder.
    fn browse_toggle_walk(&mut self) {
        let Some(b) = self.browse.as_mut() else { return };
        if b.recursive {
            let dir = b.dir.clone();
            self.browse_show(dir, None, true);
            return;
        }
        if let Some(c) = b.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        b.gen += 1;
        b.recursive = true;
        b.searching = true;
        let cancel = Arc::new(AtomicBool::new(false));
        b.cancel = Some(cancel.clone());
        let (gen, root, hidden) = (b.gen, b.dir.clone(), b.hidden);
        let (tx, proxy) = (self.ext_tx.clone(), self.proxy.clone());
        std::thread::spawn(move || {
            let found = browse::walk(&root, hidden, &cancel, browse::WALK_CAP, browse::WALK_DEPTH);
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(Ext::Walk(gen, found));
                let _ = proxy.send_event(());
            }
        });
        let title = self.browse_title();
        if let Overlay::Pick(p) = &mut self.overlay {
            p.title = title;
        }
    }

    /// Walk results reach the UI thread as `Ext::Walk` through the ext channel and the event-loop proxy.
    fn browse_walked(&mut self, gen: u64, found: Vec<browse::Entry>) {
        match &mut self.browse {
            Some(b) if b.gen == gen && b.recursive => {
                b.searching = false;
                b.cancel = None;
            }
            _ => return, // stale or closed
        }
        let n = found.len();
        let items: Vec<PickItem> = if found.is_empty() {
            vec![PickItem { label: "(no files below here)".into(), detail: String::new(), right: String::new(), act: Act::Nothing, group: Group::Plain, bonus: 0 }]
        } else {
            found.into_iter().map(|e| browse_item(e)).collect()
        };
        let title = self.browse_title();
        if let Overlay::Pick(p) = &mut self.overlay {
            if p.kind == PickKind::Browse {
                p.title = title;
                p.set_items(items);
            }
        }
        if n >= browse::WALK_CAP {
            self.msg(format!("Search stopped at {n} files"));
        }
    }

    fn browse_key(&mut self, token: String, ch: Option<char>, el: &ActiveEventLoop) {
        let Overlay::Pick(pk) = &mut self.overlay else { return };
        let empty = pk.query.is_empty();
        let Some(b) = self.browse.as_ref() else { return };
        let (dir, hidden, sort) = (b.dir.clone(), b.hidden, b.sort);
        match token.as_str() {
            "<Esc>" => {
                self.browse_close();
                self.overlay = Overlay::None;
            }
            "<C-u>" => pk.clear_query(),
            "<Down>" | "<C-n>" => pk.move_sel(1),
            "<Up>" | "<C-p>" => pk.move_sel(-1),
            "<PgDn>" | "<C-d>" => pk.move_sel(10),
            "<PgUp>" => pk.move_sel(-10),
            "<CR>" | "<C-CR>" => {
                let act = pk.current().map(|i| i.act.clone());
                match act {
                    Some(Act::Browse(d)) if token == "<CR>" => self.browse_show(d, None, false),
                    Some(Act::OpenPath(p)) if token == "<C-CR>" => {
                        match std::env::current_exe().and_then(|exe| {
                            std::process::Command::new(exe).arg(&p).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn()
                        }) {
                            Ok(mut child) => {
                                std::thread::spawn(move || {
                                    let _ = child.wait();
                                });
                                self.msg(format!("Opened {} in a new window", p.display()));
                            }
                            Err(e) => self.err(format!("new window: {e}")),
                        }
                    }
                    Some(a @ Act::OpenPath(_)) => {
                        self.browse_close();
                        self.overlay = Overlay::None;
                        self.run_act(a, el);
                    }
                    _ => {}
                }
            }
            "<BS>" if empty => {
                let parent = browse::parent(&dir);
                if parent == dir {
                    return;
                }
                self.browse_show(parent, Some(dir), false);
            }
            "<BS>" => pk.backspace(),
            "<Tab>" => self.browse_toggle_walk(),
            "<C-h>" => {
                if let Some(b) = self.browse.as_mut() {
                    b.hidden = !hidden;
                }
                self.browse_relist();
                self.msg(format!("Hidden files: {}", if hidden { "off" } else { "on" }));
            }
            "<C-s>" => {
                let next = sort.next();
                if let Some(b) = self.browse.as_mut() {
                    b.sort = next;
                }
                self.browse_relist();
                self.msg(format!("Sort: {}", next.name()));
            }
            _ => {
                if let Some(c) = ch.filter(|c| !c.is_control()) {
                    if c == '~' && empty {
                        self.browse_show(Self::home_dir(), None, false);
                    } else {
                        pk.type_char(c);
                    }
                }
            }
        }
    }

    /// Re-read the current folder (or restart the walk) after hidden/sort changed, keeping the query.
    fn browse_relist(&mut self) {
        let Some(b) = self.browse.as_ref() else { return };
        let (dir, rec) = (b.dir.clone(), b.recursive);
        self.browse_show(dir, None, true);
        if rec {
            self.browse_toggle_walk();
        }
    }

    fn open_file(&mut self, mut path: PathBuf) {
        if path.is_relative() {
            path = std::env::current_dir().unwrap_or_default().join(path);
        }
        self.save_state();
        self.msg(format!("Opening {}...", path.display()));
        self.opening = Some((path.clone(), None));
        self.reload_again = false;
        let _ = self.render.req_tx.send(Cmd::Open(path));
    }

    fn open_recent(&mut self) {
        let items: Vec<PickItem> = match &self.db {
            Some(db) => db.recent(60).into_iter().map(|(p, t)| {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let dir = p.parent().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
                PickItem { label: name, detail: dir, right: ago(t), act: Act::Open(p.to_string_lossy().into_owned()), group: Group::Plain, bonus: 0 }
            }).collect(),
            None => Vec::new(),
        };
        self.overlay = Overlay::Pick(Pick::new(PickKind::Recent, "Recent files", items));
    }

    // ---- synctex ------------------------------------------------------------------------

    fn synctex_view(&mut self, input: &str, line: u32, col: u32) {
        if !self.cfg.synctex {
            return self.err("synctex is off (set synctex true)".into());
        }
        match synctex::view(&self.path, input, line, col) {
            Ok(v) => {
                let p = (v.page as usize).min(self.layout.len() - 1);
                let (vw, vh) = self.vp_pt();
                self.jumps.push(self.sy);
                self.sy = self.layout.top(p) + v.rect[1] - vh / 3.0;
                self.sx = self.layout.left(p) + v.rect[0] - vw / 2.0;
                self.clamp_scroll();
                self.flash = Some((p as u32, v.rect));
                self.msg(format!("{input}:{line} -> page {}", p + 1));
            }
            Err(e) => self.err(e),
        }
        self.redraw();
    }

    /// Ctrl+click: source location of the clicked point, handed to `synctex-editor-command`.
    fn synctex_edit(&mut self) {
        if !self.cfg.synctex {
            return;
        }
        let s = self.scale();
        let (mx, my) = (self.cursor.0 as f32, self.cursor.1 as f32);
        if my >= self.doc_h() as f32 {
            return;
        }
        let (xp, yp) = (self.x0() + mx / s, self.sy + my / s);
        let (p, lx, ly) = self.page_point(xp, yp);
        match synctex::edit(&self.path, p as u32, lx, ly) {
            Err(e) => self.err(e),
            Ok(ed) => {
                if self.cfg.synctex_editor_command.trim().is_empty() {
                    self.msg(format!("{}:{} (set synctex-editor-command to open it in your editor)", ed.input, ed.line));
                } else {
                    match synctex::expand(&self.cfg.synctex_editor_command, &ed.input, ed.line, ed.column).and_then(|a| synctex::spawn_detached(&a)) {
                        Ok(()) => self.msg(format!("Editor: {}:{}", ed.input, ed.line)),
                        Err(e) => self.err(e),
                    }
                }
            }
        }
        self.redraw();
    }

    /// Reopen the current file in place: the renderer keeps the old document unless the new one opens, and
    /// `on_opened` restores page, offset and zoom.
    fn start_reload(&mut self) {
        if self.opening.is_some() {
            self.reload_again = true;
            return;
        }
        self.opening = Some((self.path.clone(), Some(self.view_pos())));
        let _ = self.render.req_tx.send(Cmd::Open(self.path.clone()));
    }

    /// Start or stop the auto-reload watch to match the option and the open file.
    fn sync_watch(&mut self) {
        let want = self.cfg.auto_reload && !self.float_solo && self.window.is_some();
        if let Some((p, _)) = &self.watch {
            if want && *p == self.path {
                return;
            }
        }
        self.watch = None; // Drop stops the thread and closes the inotify fd
        if want {
            if let Some(w) = crate::watch::Watch::spawn(&self.path, self.ext_tx.clone(), self.proxy.clone()) {
                self.watch = Some((self.path.clone(), w));
            }
        }
    }

    fn on_ext(&mut self, e: Ext, el: &ActiveEventLoop) {
        match e {
            Ext::FileChanged => {
                if self.cfg.auto_reload {
                    self.start_reload();
                }
            }
            Ext::Notice(m, e) => {
                if e { self.err(m) } else { self.msg(m) }
            }
            Ext::Signal => el.exit(),
            Ext::Walk(gen, found) => self.browse_walked(gen, found),
            Ext::Exec(line) if debug() && line.starts_with("debug-shot ") => {
                self.shot = Some(PathBuf::from(line["debug-shot ".len()..].trim()));
                self.redraw();
            }
            Ext::Exec(line) if debug() && line.starts_with("debug-key ") => {
                // developer aid: feed a key token as if typed (the compositor may not deliver real keys)
                let tok = line["debug-key ".len()..].trim().to_string();
                let ch = Some(tok.chars().next().filter(|_| tok.chars().count() == 1)).flatten();
                self.on_key(tok, ch, el);
            }
            Ext::Exec(line) if debug() && line.starts_with("debug-drag ") => {
                // developer aid: a left-button drag between two window points ("alt" as 5th word holds Alt)
                let v: Vec<&str> = line["debug-drag ".len()..].split_whitespace().collect();
                let n: Vec<f64> = v.iter().take(4).filter_map(|x| x.parse().ok()).collect();
                if n.len() == 4 {
                    let saved = self.mods;
                    if v.get(4) == Some(&"alt") {
                        self.mods = ModifiersState::ALT;
                    }
                    self.cursor = (n[0], n[1]);
                    self.mouse_press();
                    self.cursor = (n[2], n[3]);
                    self.mouse_move();
                    self.mouse_release();
                    self.mods = saved;
                }
            }
            Ext::Exec(line) if debug() && line.starts_with("debug-hover ") => {
                // developer aid: rest the mouse at a window point (the hover timer then fires as usual)
                let n: Vec<f64> = line["debug-hover ".len()..].split_whitespace().filter_map(|x| x.parse().ok()).collect();
                if n.len() == 2 {
                    self.cursor = (n[0], n[1]);
                    self.mouse_move();
                    self.update_hover();
                }
            }
            Ext::Exec(line) if debug() && line.starts_with("debug-click") => {
                self.mouse_button(MouseButton::Left);
            }
            Ext::Exec(line) if debug() && line.starts_with("debug-state") => {
                if let Some(p) = &self.pin {
                    eprintln!("debug-pin: page {} mul {} sx {} sy {} focus {} pending {} key {:?}", p.page, p.mul, p.sx, p.sy, p.focus, p.pending.len(), self.pin_scale_key());
                }
                eprintln!("debug-state: page {} sy {} sx {} zoom {} vp {:?} book {} len {} present {} tiles {} pending {}", self.current_page() + 1, self.sy, self.sx, self.zoom, self.vp, self.book, self.layout.len(), self.present.is_some(), self.cache.len(), self.pending.len());
            }
            Ext::Exec(line) if debug() && line.starts_with("debug-mem") => {
                extern "C" {
                    fn malloc_info(o: i32, f: *mut std::ffi::c_void) -> i32;
                    fn fopen(p: *const std::os::raw::c_char, m: *const std::os::raw::c_char) -> *mut std::ffi::c_void;
                    fn fclose(f: *mut std::ffi::c_void) -> i32;
                }
                eprintln!("debug-mem: tile cache {} bytes in {} tiles", self.cache.bytes(), self.cache.len());
                unsafe {
                    let f = fopen(c"/tmp/claude-1000/mallinfo.xml".as_ptr(), c"w".as_ptr());
                    if !f.is_null() {
                        malloc_info(0, f);
                        fclose(f);
                    }
                }
            }
            Ext::Exec(line) if debug() && line.starts_with("debug-pinch") => {
                // developer aid: a synthetic pinch of 20 steps from 1.0 to the given scale
                let to: f64 = line.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(2.0);
                let (tx, proxy, sid) = (self.ext_tx.clone(), self.proxy.clone(), self.main_sid);
                std::thread::spawn(move || {
                    let send = |e| {
                        let _ = tx.send(e);
                        let _ = proxy.send_event(());
                    };
                    send(Ext::PinchBegin(sid));
                    for i in 1..=20 {
                        std::thread::sleep(Duration::from_millis(30));
                        send(Ext::PinchUpdate(1.0 + (to - 1.0) * i as f64 / 20.0));
                    }
                    std::thread::sleep(Duration::from_millis(600));
                    send(Ext::PinchEnd);
                });
            }
            Ext::Exec(line) => match keys::parse(&line) {
                Ok(c) => self.exec(c, None, el),
                Err(e) => self.err(e),
            },
            Ext::Goto(p) => {
                self.jumps.push(self.sy);
                self.goto_page(p.max(1) as usize - 1);
            }
            Ext::Open(p) => self.exec(Command::Open(p.to_string_lossy().into_owned()), None, el),
            Ext::Synctex { input, line, column } => self.synctex_view(&input, line, column),
            Ext::PinchBegin(_) if self.present.is_some() => {}
            Ext::PinchBegin(surface) => {
                let float = self.float.as_ref().is_some_and(|f| f.sid == surface);
                let base = if float { self.float.as_ref().map_or(1.0, |f| f.zoom) } else { self.zoom };
                self.pinch = Some((base, float));
            }
            Ext::PinchUpdate(scale) => {
                if let Some((base, float)) = self.pinch {
                    let z = base * scale as f32;
                    if float {
                        self.in_float_view(|a| {
                            a.float_fit_off();
                            a.pinch_zoom(z);
                        });
                    } else {
                        self.pinch_zoom(z);
                    }
                }
            }
            Ext::PinchEnd => {
                self.pinch = None;
                self.zoom_hold = false;
                self.zoom_settle = None;
            }
        }
        self.redraw();
    }

    /// `gi`: ask the renderer to cycle the override of the image under the cursor / the largest visible one.
    fn image_toggle(&mut self) {
        let s = self.scale();
        let (vw, vh) = self.vp_pt();
        let x0 = self.x0();
        let pages = self
            .layout
            .visible(self.sy, self.sy + vh)
            .map(|p| {
                let (l, t) = (self.layout.left(p), self.layout.top(p));
                (p as u32, [x0 - l, self.sy - t, x0 - l + vw, self.sy - t + vh])
            })
            .collect();
        let (mx, my) = (self.cursor.0 as f32, self.cursor.1 as f32);
        let cursor = (mx >= 0.0 && my >= 0.0 && my < self.doc_h() as f32 && mx < self.vp.0 as f32).then(|| {
            let (xp, yp) = (x0 + mx / s, self.sy + my / s);
            let (p, lx, ly) = self.page_point(xp, yp);
            (p as u32, lx, ly)
        });
        let _ = self.render.req_tx.send(Cmd::ToggleImage(ImagePick { recolor: self.cfg.effective_recolor(), pages, cursor }));
    }

    fn on_image_toggled(&mut self, r: Result<Toggled, String>) {
        match r {
            Err(e) => self.err(e),
            Ok(t) => {
                // tiles already rendered carry the old look
                self.invalidate(true);
                let look = if t.auto_recolored { "recolor" } else { "keep" };
                self.msg(match t.ovr {
                    Ovr::Auto => format!("image: auto ({look})"),
                    o => format!("image: {} (override)", o.name()),
                });
            }
        }
    }

    /// Pages to draw for a view `vh` points tall: the visible ones, or the single page of a presentation.
    fn shown_pages(&self, vh: f32) -> std::ops::RangeInclusive<usize> {
        match &self.present {
            Some(p) => p.page..=p.page,
            None => self.layout.visible(self.sy, self.sy + vh),
        }
    }

    // ---- presentation -------------------------------------------------------------------

    /// F5 / `:present`: fullscreen, the current page fitted to the screen, no statusbar; ends the presentation if running.
    fn toggle_present(&mut self) {
        if self.present.is_some() {
            return self.end_present();
        }
        let Some(w) = self.window.clone() else { return };
        if self.float_solo || !matches!(self.overlay, Overlay::None) || self.mode != Mode::Normal {
            return self.err("Close the overlay first".into());
        }
        let saved = PresentSaved { sx: self.sx, sy: self.sy, zoom: self.zoom, book: self.book, was_fullscreen: w.fullscreen().is_some() };
        let page = self.current_page();
        self.close_popup();
        self.hover.cancel();
        self.message = None;
        self.highlight = false;
        self.unpresent = None;
        if self.book {
            self.book = false;
            self.layout = self.make_layout(self.layout.sizes().to_vec());
        }
        if !saved.was_fullscreen {
            w.set_fullscreen(Some(winit::window::Fullscreen::Borderless(None)));
        }
        w.set_cursor_visible(false);
        self.present = Some(Present { page, saved });
        self.present_fit();
    }

    /// Leave the presentation and put page, offset and zoom back exactly as they were.
    fn end_present(&mut self) {
        let Some(pr) = self.present.take() else { return };
        let s = pr.saved;
        if s.book != self.book {
            self.book = s.book;
            self.layout = self.make_layout(self.layout.sizes().to_vec());
        }
        (self.zoom, self.sx, self.sy) = (s.zoom, s.sx, s.sy);
        if let Some(w) = &self.window {
            w.set_cursor_visible(true);
            if !s.was_fullscreen {
                w.set_fullscreen(None);
                // the window is still screen-sized until the compositor answers: restore again when it has
                self.unpresent = Some((s.zoom, s.sx, s.sy));
            }
        }
        self.invalidate(false);
        self.redraw();
    }

    /// Zoom so the presented page fits the whole window, then centre it.
    fn present_fit(&mut self) {
        let Some(page) = self.present.as_ref().map(|p| p.page) else { return };
        let (w, h) = self.layout.size(page);
        let z = ((self.vp.0 as f32 / w).min(self.vp.1 as f32 / h) / self.dpi).clamp(MIN_ZOOM, MAX_ZOOM);
        if (z - self.zoom).abs() > 1e-6 {
            self.zoom = z;
            self.invalidate(false);
        }
        self.pin_present();
        self.redraw();
    }

    /// Scroll so the presented page is centred in the window.
    fn pin_present(&mut self) {
        let Some(page) = self.present.as_ref().map(|p| p.page) else { return };
        let (vw, vh) = self.vp_pt();
        let (w, h) = self.layout.size(page);
        self.sy = self.layout.top(page) - (vh - h) / 2.0;
        self.sx = self.layout.left(page) - (vw - w) / 2.0;
    }

    /// Move the presentation by `d` pages (exactly one per key press or click).
    fn present_go(&mut self, d: isize) {
        let Some(pr) = self.present.as_mut() else { return };
        let np = (pr.page as isize + d).clamp(0, self.layout.len() as isize - 1) as usize;
        if np != pr.page {
            pr.page = np;
            self.present_fit();
        }
    }

    fn mouse_button(&mut self, b: MouseButton) {
        match b {
            MouseButton::Left => self.present_go(1),
            MouseButton::Right => self.present_go(-1),
            _ => {}
        }
    }

    fn present_key(&mut self, token: &str, ch: Option<char>) {
        match (token, ch) {
            ("<Esc>" | "<F5>", _) | (_, Some('q')) => self.end_present(),
            ("<Space>" | "<Down>" | "<Right>" | "<PgDn>", _) | (_, Some('j' | 'J')) => self.present_go(1),
            ("<BS>" | "<S-Space>" | "<Up>" | "<Left>" | "<PgUp>", _) | (_, Some('k' | 'K')) => self.present_go(-1),
            _ => {}
        }
    }

    /// The page under the content point (`xp`, `yp`) and the point in that page's own coordinates: the one
    /// transform every hit test (links, previews, synctex, images) goes through.
    fn page_point(&self, xp: f32, yp: f32) -> (usize, f32, f32) {
        let p = self.layout.page_at_xy(xp, yp);
        (p, xp - self.layout.left(p), yp - self.layout.top(p))
    }

    fn current_page(&self) -> usize {
        self.layout.page_at(self.sy + self.vp_pt().1 / 2.0)
    }

    /// Bump the generation so queued renders are dropped; optionally forget cached tiles.
    fn invalidate(&mut self, clear_cache: bool) {
        if !self.in_float {
            self.render.gen.fetch_add(1, Ordering::Relaxed);
        }
        if clear_cache {
            self.cache.clear();
        }
        self.pending.clear();
        if let Some(p) = self.pin.as_mut() {
            p.pending.clear();
        }
        if let Some(f) = self.float.as_mut() {
            // queued float requests died with the generation; ask for them again
            f.pending.clear();
            if let Some(w) = &f.window {
                w.request_redraw();
            }
        }
    }

    fn set_zoom(&mut self, z: f32) {
        let z = z.clamp(MIN_ZOOM, MAX_ZOOM);
        if (z - self.zoom).abs() < 1e-6 {
            return;
        }
        let (vw, vh) = self.vp_pt();
        let (cx, cy) = (self.x0() + vw / 2.0, self.sy + vh / 2.0);
        self.zoom = z;
        let (vw, vh) = self.vp_pt();
        self.sx = cx - vw / 2.0;
        self.sy = cy - vh / 2.0;
        self.clamp_scroll();
        self.invalidate(false);
    }

    /// Zoom keeping the point under the pointer fixed.
    fn zoom_at(&mut self, z: f32, mx: f32, my: f32) {
        let z = z.clamp(MIN_ZOOM, MAX_ZOOM);
        if (z - self.zoom).abs() < 1e-6 {
            return;
        }
        let s = self.scale();
        let (px, py) = (self.x0() + mx / s, self.sy + my / s);
        self.zoom = z;
        let s2 = self.scale();
        self.sx = px - mx / s2;
        self.sy = py - my / s2;
        self.clamp_scroll();
        self.invalidate(false);
    }

    /// A continuous zoom step (pinch, Ctrl+wheel): scaled cached tiles only until it pauses.
    fn pinch_zoom(&mut self, z: f32) {
        let (mx, my) = (self.cursor.0 as f32, self.cursor.1 as f32);
        self.zoom_hold = true;
        self.zoom_settle = Some(Instant::now() + Duration::from_millis(180));
        self.zoom_at(z, mx, my);
        self.redraw();
    }

    fn zoom_factor(&self, n: i32) -> f32 {
        (1.0 + self.cfg.zoom_step / 100.0).powi(n)
    }

    fn goto_arg(&mut self, g: crate::pages::GotoArg) {
        let map = self.analysis.as_ref().map(|a| &a.page_map);
        match crate::pages::resolve_goto(map, g, self.cfg.goto_printed, self.layout.len() as u32) {
            Ok((p, note)) => {
                self.jumps.push(self.sy);
                self.goto_page(p as usize);
                if let Some(n) = note {
                    self.err(n);
                }
            }
            Err(e) => self.err(e),
        }
    }

    fn goto_page(&mut self, p: usize) {
        if let Some(pr) = self.present.as_mut() {
            pr.page = p.min(self.layout.len() - 1);
            return self.present_fit();
        }
        self.sy = self.layout.row_top(p.min(self.layout.len() - 1));
        self.clamp_scroll();
    }

    /// Jump to `y` points below the page top (a little context is kept above).
    fn goto_page_y(&mut self, p: usize, y: Option<f32>) {
        let p = p.min(self.layout.len() - 1);
        self.sy = match y {
            Some(y) => (self.layout.top(p) + y - 24.0).max(self.layout.top(p)),
            None => self.layout.top(p),
        };
        self.clamp_scroll();
    }

    fn scroll_by(&mut self, dx_px: f32, dy_px: f32) {
        let s = self.scale();
        self.sx += dx_px / s;
        self.sy += dy_px / s;
        self.clamp_scroll();
    }

    fn jump_to_hit(&mut self, h: Hit) {
        let p = h.page as usize;
        let (vw, vh) = self.vp_pt();
        self.sy = self.layout.top(p) + h.rect[1] - vh / 3.0;
        self.sx = self.layout.left(p) + h.rect[0] - vw / 2.0;
        self.clamp_scroll();
        self.highlight = true;
    }

    // ---- commands -----------------------------------------------------------------------

    fn exec(&mut self, cmd: Command, count: Option<u32>, el: &ActiveEventLoop) {
        let n = count.unwrap_or(1).max(1);
        let step = self.cfg.scroll_step * self.dpi * n as f32;
        match cmd {
            Command::ScrollDown => self.scroll_by(0.0, step),
            Command::ScrollUp => self.scroll_by(0.0, -step),
            Command::ScrollLeft => self.scroll_by(-step, 0.0),
            Command::ScrollRight => self.scroll_by(step, 0.0),
            Command::HalfPageDown => self.scroll_by(0.0, self.doc_h() as f32 / 2.0 * n as f32),
            Command::HalfPageUp => self.scroll_by(0.0, -(self.doc_h() as f32) / 2.0 * n as f32),
            Command::NextPage => self.goto_page(self.layout.step(self.current_page(), n as isize)),
            Command::PrevPage => self.goto_page(self.layout.step(self.current_page(), -(n as isize))),
            Command::FirstPage | Command::LastPage if count.is_some() => self.goto_arg(crate::pages::GotoArg::Number(n)),
            Command::FirstPage => self.goto_page(0),
            Command::LastPage => self.goto_page(self.layout.len() - 1),
            Command::Goto(a) => match crate::pages::parse_goto(&a) {
                Ok(g) => self.goto_arg(g),
                Err(e) => self.err(e),
            },
            Command::ZoomIn => self.set_zoom(self.zoom * self.zoom_factor(n as i32)),
            Command::ZoomOut => self.set_zoom(self.zoom / self.zoom_factor(n as i32)),
            Command::ZoomReset => self.set_zoom(1.0),
            Command::Zoom(pct) => self.set_zoom(pct / 100.0),
            Command::FitWidth => {
                let p = self.current_page();
                self.set_zoom(self.vp.0 as f32 / self.layout.row_size(p).0 / self.dpi);
                self.goto_page(p);
                self.sx = self.layout.row_span(p).0; // the spread may be narrower than the widest one: start at its edge
                self.clamp_scroll();
            }
            Command::FitPage => {
                let p = self.current_page();
                let (w, h) = self.layout.row_size(p);
                self.set_zoom((self.vp.0 as f32 / w).min(self.doc_h() as f32 / h) / self.dpi);
                self.goto_page(p);
                self.sx = self.layout.row_span(p).0;
                self.clamp_scroll();
            }
            Command::Book if self.present.is_some() => {}
            Command::Present => self.toggle_present(),
            Command::Book => self.set_book(!self.book),
            Command::ToggleRecolor => {
                self.cfg.recolor.enabled = !self.cfg.recolor.enabled;
                self.apply_config();
                self.msg(if self.cfg.recolor.enabled { "recolor: on" } else { "recolor: off (original)" }.into());
            }
            Command::ImageToggle => self.image_toggle(),
            Command::ToggleStatusbar => {
                self.cfg.statusbar = !self.cfg.statusbar;
                self.clamp_scroll();
            }
            Command::ToggleBlur => {
                self.cfg.window_blur = !self.cfg.window_blur;
                self.apply_config();
                self.msg(format!("window-blur: {}", self.cfg.window_blur));
            }
            Command::Quit => el.exit(),
            Command::SetMarkPrompt | Command::JumpMarkPrompt => {
                self.mark_prompt = Some(cmd == Command::SetMarkPrompt);
                self.msg(if cmd == Command::SetMarkPrompt { "Set mark: a-z, A-Z global".into() } else { "Jump to mark".into() });
            }
            Command::Mark(set, c) => {
                if set { self.set_mark(c) } else { self.jump_mark(c, el) }
            }
            Command::Bmark(n) => self.bookmark_here(n),
            Command::Blist => self.open_blist(),
            Command::Palette => self.open_palette(),
            Command::Float => self.open_float(el),
            Command::Profile(n) => self.apply_profile(&n, true),
            Command::ProfileCycle => self.cycle_profile(),
            Command::Recent => self.open_recent(),
            Command::Bdelete(n) => {
                let ok = matches!((&self.db, &self.key), (Some(d), Some(k)) if d.delete_bookmark(k, &n));
                if ok { self.msg(format!("Deleted bookmark '{n}'")) } else { self.err(format!("No bookmark '{n}'")) }
            }
            Command::Bjump(n) => match self.db.as_ref().zip(self.key.as_ref()).and_then(|(d, k)| d.bookmark(k, &n)) {
                Some((page, y)) => self.goto_saved(page, y),
                None => self.err(format!("No bookmark '{n}'")),
            },
            Command::SynctexView(f, l, c) => self.synctex_view(&f, l, c),
            Command::CommandMode => self.overlay = Overlay::Input(InputBar::new(':')),
            Command::SearchForward => self.open_search_bar('/'),
            Command::SearchBackward => self.open_search_bar('?'),
            Command::Search(q) => self.start_search(q, true),
            Command::BSearch(q) => self.start_search(q, false),
            Command::SearchNext | Command::SearchPrev => {
                let fwd = cmd == Command::SearchNext;
                let hit = self.search.as_mut().and_then(|s| {
                    let d = if fwd { s.forward } else { !s.forward };
                    s.step(d)
                });
                match hit {
                    Some(h) => self.jump_to_hit(h),
                    None => self.err("No search results".into()),
                }
            }
            Command::ClearHighlight => {
                self.highlight = false;
                self.snip_armed = false;
                self.clear_selection();
            }
            Command::Follow => self.start_hints(),
            Command::JumpBack => {
                if let Some(y) = self.jumps.back(self.sy) {
                    self.sy = y;
                    self.clamp_scroll();
                }
            }
            Command::JumpForward => {
                if let Some(y) = self.jumps.forward() {
                    self.sy = y;
                    self.clamp_scroll();
                }
            }
            Command::Help => self.overlay = Overlay::Help(Help::new(&self.keymap)),
            Command::Previews => match &self.pv {
                Some(pv) => self.overlay = Overlay::List(PList::new(&pv.targets)),
                None => self.err("No previews (analysis pending, or `previews` is off)".into()),
            },
            Command::PreviewHints => self.start_preview_hints(),
            Command::PopupClose => self.close_popup(),
            Command::PopupJump => self.popup_jump(),
            Command::PopupDown | Command::PopupUp => {
                let d = (self.cfg.scroll_step * self.dpi * n as f32) as i32;
                if let Some(p) = self.popup.as_mut() {
                    p.scroll_by(if cmd == Command::PopupDown { d } else { -d });
                }
            }
            Command::PopupZoomIn | Command::PopupZoomOut => {
                if let Some(p) = self.popup.as_mut() {
                    p.zoom = (if cmd == Command::PopupZoomIn { p.zoom * 1.25 } else { p.zoom / 1.25 }).clamp(0.4, 4.0);
                    self.request_popup();
                }
            }
            Command::PopupYank => {
                if let Some(smi) = self.popup.as_ref().and_then(|p| p.smiles.clone()) {
                    self.to_clipboard(smi);
                } else if let Some(n) = self.popup.as_ref().and_then(|p| p.note.clone()) {
                    self.to_clipboard(n);
                } else if let (Some(p), Some(pv)) = (&self.popup, &self.pv) {
                    let t = &pv.targets[p.target as usize];
                    self.yank_pending = true;
                    let _ = self.render.req_tx.send(Cmd::Text { page: t.page, rect: t.rect });
                }
            }
            Command::Index => self.mode = if self.mode == Mode::Index { Mode::Normal } else { Mode::Index },
            Command::IndexDown => self.index.down(n as usize),
            Command::IndexUp => self.index.up(n as usize),
            Command::IndexExpand => self.index.expand(),
            Command::IndexCollapse => self.index.collapse(),
            Command::IndexFirst => self.index.first(),
            Command::IndexLast => self.index.last(),
            Command::IndexClose => self.mode = Mode::Normal,
            Command::IndexSelect => {
                if let Some(it) = self.index.current().cloned() {
                    match (it.page, it.uri) {
                        (Some(p), _) => {
                            self.jumps.push(self.sy);
                            self.goto_page_y(p as usize, it.y);
                            self.mode = Mode::Normal;
                        }
                        (None, Some(u)) => {
                            if let Err(e) = open_external(&u) {
                                self.err(e);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Command::Set(..) | Command::Map(..) | Command::Unmap(..) => {
                if let Err(e) = self.apply_setting(cmd) {
                    self.err(e);
                }
                self.apply_config();
            }
            Command::Open(p) => self.open_file(PathBuf::from(p)),
            Command::Browse(arg) => self.open_browse(arg),
            Command::Reload => self.start_reload(),
            Command::Ocr => {
                self.start_analysis(true, false);
                if self.job.is_some() {
                    self.msg("OCR started (see statusbar)".into());
                }
            }
            Command::OcrCancel => {
                if self.job.is_some() {
                    self.cancel_job();
                    self.msg("Analysis cancelled".into());
                } else {
                    self.err("No job running".into());
                }
            }
            Command::Reindex => self.start_analysis(false, true),
            Command::WriteIndex(path, force) => self.write_index(path, force),
            Command::CopySelection => self.copy_selection(),
            Command::Highlight => self.highlight_selection(),
            Command::HlColor(c) => self.set_hl_color(c),
            Command::Note(t) => self.note_selection(t),
            Command::HDelete => self.delete_selection_highlight(),
            Command::HList => self.open_hlist(),
            Command::Chem => self.open_chem_list(),
            Command::HExport(p) => self.export_highlights(p),
            Command::HWrite(p, force) => self.write_highlights_pdf(p, force),
            Command::Snip => self.arm_snip(false),
            Command::SnipText => self.arm_snip(true),
            Command::Pin => self.toggle_pin(),
            Command::PinFocus => self.pin_focus_toggle(),
            Command::ReloadConfig => {
                self.load_config();
                if self.message.is_none() {
                    self.msg("Config reloaded".into());
                }
            }
        }
        self.redraw();
    }

    fn redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn write_index(&mut self, path: Option<String>, force: bool) {
        if self.auto_items.is_empty() {
            return self.err("No generated index (wait for analysis or :reindex)".into());
        }
        if self.job.is_some() {
            return self.err("A background job is running; try again when it finishes".into());
        }
        let dst = match path {
            Some(p) => PathBuf::from(p),
            None => {
                let stem = self.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                self.path.with_file_name(format!("{stem}.indexed.pdf"))
            }
        };
        if dst == self.path {
            return self.err("Refusing to overwrite the original".into());
        }
        if dst.exists() && !force {
            return self.err(format!("{} exists; use :writeindex! to overwrite", dst.display()));
        }
        let (src, d) = (self.path.display().to_string(), dst.display().to_string());
        self.spawn_job(&["--write-index", &src, &d], JobKind::WriteIndex(dst));
        self.job_status = Some("writing index...".into());
    }

    // ---- search -------------------------------------------------------------------------

    fn open_search_bar(&mut self, prefix: char) {
        self.pre_search_sy = self.sy;
        self.overlay = Overlay::Input(InputBar::new(prefix));
    }

    fn start_search(&mut self, q: String, forward: bool) {
        if q.is_empty() {
            self.search = None;
            self.highlight = false;
            let _ = self.render.req_tx.send(Cmd::CancelSearch);
            return;
        }
        self.search_id += 1;
        self.highlight = true;
        self.search = Some(Search::new(self.search_id, q.clone(), forward));
        let _ = self.render.req_tx.send(Cmd::Search(SearchReq {
            id: self.search_id,
            case_sensitive: case_sensitive(&q),
            query: q,
            forward,
            start_page: self.current_page() as u32,
        }));
    }

    // ---- links --------------------------------------------------------------------------

    fn follow(&mut self, t: &Target) {
        match t {
            Target::Page(p, y) => {
                self.jumps.push(self.sy);
                self.goto_page_y(*p as usize, *y);
            }
            Target::Uri(u) => match open_external(u) {
                Ok(()) => self.msg(format!("Opened {u}")),
                Err(e) => self.err(e),
            },
        }
    }

    /// Screen position (px) of the page's top-left corner.
    fn page_origin(&self, p: usize) -> (i64, i64) {
        let s = self.scale();
        (
            ((self.layout.left(p) - self.x0()) * s).round() as i64,
            ((self.layout.top(p) - self.sy) * s).round() as i64,
        )
    }

    fn visible_links(&self) -> Vec<(u32, [f32; 4], Target)> {
        let (_, vh) = self.vp_pt();
        let mut out = Vec::new();
        for p in self.shown_pages(vh) {
            for l in self.links.get(&(p as u32)).map(|v| v.as_slice()).unwrap_or(&[]) {
                let (_, py) = self.page_origin(p);
                let s = self.scale();
                let (y0, y1) = (py as f32 + l.rect[1] * s, py as f32 + l.rect[3] * s);
                if y1 > 0.0 && y0 < self.doc_h() as f32 {
                    out.push((p as u32, l.rect, l.target.clone()));
                }
            }
        }
        out
    }

    fn start_hints(&mut self) {
        let links = self.visible_links();
        if links.is_empty() {
            self.err("No links on screen".into());
            return;
        }
        let labels = hint_labels(links.len(), HINT_ALPHABET);
        let items = links
            .into_iter()
            .zip(labels)
            .map(|((page, rect, target), label)| HintItem { page, rect, label, target, pv: None })
            .collect();
        self.overlay = Overlay::Hints(Hints { typed: String::new(), items });
    }

    fn click(&mut self) {
        let s = self.scale();
        let (mx, my) = (self.cursor.0 as f32, self.cursor.1 as f32);
        if my >= self.doc_h() as f32 {
            return;
        }
        let (xp, yp) = (self.x0() + mx / s, self.sy + my / s);
        let (p, lx, ly) = self.page_point(xp, yp);
        if self.click_marker() {
            return;
        }
        let hit = self.links.get(&(p as u32)).and_then(|ls| {
            ls.iter().find(|l| lx >= l.rect[0] && lx <= l.rect[2] && ly >= l.rect[1] && ly <= l.rect[3]).map(|l| l.target.clone())
        });
        if let Some(t) = hit {
            self.follow(&t);
            self.redraw();
        }
    }

    // ---- previews -----------------------------------------------------------------------

    fn refs_for(&mut self, page: u32) -> &Vec<Ref> {
        if self.pv_refs.len() > 40 {
            self.pv_refs.clear();
        }
        let pv = &self.pv;
        self.pv_refs.entry(page).or_insert_with(|| pv.as_ref().map(|s| s.refs_on(page)).unwrap_or_default())
    }

    /// The reference under the mouse: (page, index on that page).
    fn ref_at(&mut self) -> Option<(u32, usize, Ref)> {
        if self.pv.is_none() || !self.cfg.previews {
            // a chemical name has no preview target; its key is offset so it never collides
            return self.chem_at().map(|(p, k, n)| (p, k, Ref { rect: [0.0; 4], target: n }));
        }
        let s = self.scale();
        let (mx, my) = (self.cursor.0 as f32, self.cursor.1 as f32);
        if my >= self.doc_h() as f32 || mx < 0.0 || my < 0.0 {
            return None;
        }
        let (xp, yp) = (self.x0() + mx / s, self.sy + my / s);
        let (p, lx, ly) = self.page_point(xp, yp);
        let page = p as u32;
        let hit = self.refs_for(page).iter().enumerate().find(|(_, r)| lx >= r.rect[0] - 1.0 && lx <= r.rect[2] + 1.0 && ly >= r.rect[1] - 1.0 && ly <= r.rect[3] + 1.0).map(|(i, r)| (page, i, *r));
        // an existing preview reference wins over a chemical name at the same spot
        hit.or_else(|| self.chem_at().map(|(p, k, n)| (p, k, Ref { rect: [0.0; 4], target: n })))
    }

    /// Mouse moved: arm or cancel the hover timer, close a hover popup the mouse left.
    fn update_hover(&mut self) {
        let active = ((self.cfg.previews && self.pv.is_some()) || self.chem.is_some()) && self.present.is_none() && matches!(self.overlay, Overlay::None) && self.mode == Mode::Normal;
        if !active {
            return;
        }
        if self.popup.as_ref().is_some_and(|p| p.hover && p.contains(self.cursor.0, self.cursor.1)) {
            self.hover.disarm();
            return; // moved onto the popup itself
        }
        let key = self.ref_at().map(|(p, i, _)| (p, i));
        if debug() {
            eprintln!("hover: cursor {:?} -> {:?}", self.cursor, key);
        }
        if self.hover.moved(key, Instant::now(), Duration::from_millis(self.cfg.preview_hover_ms)) && self.popup.as_ref().is_some_and(|p| p.hover) {
            self.popup = None;
            self.redraw();
        }
    }

    /// Open the popup for the reference the mouse rests on.
    fn hover_fire(&mut self) {
        let Some((page, i)) = self.hover.key else { return };
        if i >= chem::CHEM_KEY {
            self.hover_chem(page, i);
            self.redraw();
            return;
        }
        let Some((target, rect)) = self.refs_for(page).get(i).map(|r| (r.target, r.rect)) else { return };
        self.open_popup(target, Some((page, rect)), true);
        self.redraw();
    }

    fn open_popup(&mut self, target: u32, from: Option<(u32, [f32; 4])>, hover: bool) {
        if target & chem::CHEM_ID != 0 {
            return self.open_chem_popup(target & !chem::CHEM_ID, from, hover);
        }
        let Some(pv) = &self.pv else { return };
        let Some(t) = pv.targets.get(target as usize) else { return };
        let map = self.analysis.as_ref().map(|a| &a.page_map);
        let at = format!("p.{}", pages::label(map, t.page));
        let delta = t.page as i64 - self.current_page() as i64;
        let far = if delta >= 30 { format!(" (ahead {delta} pages)") } else if delta <= -30 { format!(" (back {} pages)", -delta) } else { String::new() };
        let title = if t.kind == Kind::Link { format!("Destination — {at}{far}") } else { format!("{} — {at}{far}", t.title()) };
        // a target that is already fully on screen is highlighted instead of previewed
        let s = self.scale();
        let (ox, oy) = self.page_origin(t.page as usize);
        let (ty0, ty1) = (oy as f32 + t.rect[1] * s, oy as f32 + t.rect[3] * s);
        let (tx0, tx1) = (ox as f32 + t.rect[0] * s, ox as f32 + t.rect[2] * s);
        if t.kind != Kind::Link && ty0 >= 0.0 && ty1 <= self.doc_h() as f32 && tx0 >= 0.0 && tx1 <= self.vp.0 as f32 {
            self.flash = Some((t.page, t.rect));
            self.msg(format!("{} is on screen", t.title()));
            self.redraw();
            return;
        }
        let ref_rect = from.map(|(pg, r)| {
            let (ox, oy) = self.page_origin(pg as usize);
            ((ox as f32 + r[0] * s) as i32, (oy as f32 + r[1] * s) as i32, (ox as f32 + r[2] * s) as i32, (oy as f32 + r[3] * s) as i32)
        });
        let anchor = (self.cursor.0 as i32, self.cursor.1 as i32);
        if debug() {
            eprintln!("open popup target {target} hover={hover}");
        }
        self.popup = Some(Popup { target, id: 0, tile: None, zoom: 1.0, scroll: 0, hover, anchor, ref_rect, title, note: None, smiles: None, info: None, rect: (0, 0, 0, 0) });
        if !hover {
            self.mode = Mode::Popup;
        }
        self.request_popup();
    }

    fn request_popup(&mut self) {
        if self.popup.as_ref().is_some_and(|p| p.smiles.is_some()) {
            return self.request_chem_popup();
        }
        let (Some(p), Some(pv)) = (self.popup.as_mut(), self.pv.as_ref()) else { return };
        let Some(t) = pv.targets.get(p.target as usize) else { return };
        let (rw, rh) = ((t.rect[2] - t.rect[0]).max(4.0), (t.rect[3] - t.rect[1]).max(4.0));
        let base = (0.6 * self.vp.0 as f32 / rw).min(self.cfg.preview_max_scale * self.dpi);
        // tall targets shrink to fit the window, but never below 60% of the width-fit scale
        // (smaller is unreadable); beyond that the popup scrolls
        let hfit = (0.9 * self.vp.1 as f32 - 74.0 * self.dpi) / rh;
        let base = base.min(hfit.max(0.6 * base));
        // crisp, but never more than ~6 Mpx however large the region
        let s = (base * p.zoom).min((6.0e6 / (rw * rh)).sqrt()).max(0.2);
        self.popup_seq += 1;
        p.id = self.popup_seq;
        let recolor = self.applied.recolor.with_enabled(self.cfg.recolor.enabled);
        let _ = self.render.req_tx.send(Cmd::Preview(PreviewReq { id: p.id, page: t.page, rect: t.rect, scale: s, recolor }));
    }

    fn close_popup(&mut self) {
        self.popup = None;
        if self.mode == Mode::Popup {
            self.mode = Mode::Normal;
        }
    }

    fn popup_jump(&mut self) {
        if self.popup.as_ref().is_some_and(|p| p.smiles.is_some()) {
            return self.close_popup();
        }
        let Some(t) = self.popup.as_ref().and_then(|p| self.pv.as_ref().and_then(|pv| pv.targets.get(p.target as usize).cloned())) else { return };
        self.close_popup();
        if matches!(self.overlay, Overlay::List(_)) {
            self.overlay = Overlay::None;
        }
        self.jumps.push(self.sy);
        self.goto_page_y(t.page as usize, Some(t.rect[1]));
    }

    fn start_preview_hints(&mut self) {
        if (!self.cfg.previews || self.pv.is_none()) && self.chem.is_none() {
            self.err("No previews (analysis pending, or `previews` is off)".into());
            return;
        }
        let (_, vh) = self.vp_pt();
        let s = self.scale();
        let doc_h = self.doc_h() as f32;
        let mut found: Vec<(u32, [f32; 4], u32)> = Vec::new();
        for p in self.shown_pages(vh) {
            let (_, py) = self.page_origin(p);
            if self.cfg.previews && self.pv.is_some() {
                for r in self.refs_for(p as u32).clone() {
                    let (y0, y1) = (py as f32 + r.rect[1] * s, py as f32 + r.rect[3] * s);
                    if y1 > 0.0 && y0 < doc_h {
                        found.push((p as u32, r.rect, r.target));
                    }
                }
            }
        }
        if self.chem.is_some() {
            let pages: Vec<usize> = self.shown_pages(vh).collect();
            found.extend(self.chem_hints(&pages, doc_h));
        }
        if found.is_empty() {
            self.err("No previewable references on screen".into());
            return;
        }
        let labels = hint_labels(found.len(), HINT_ALPHABET);
        let items = found
            .into_iter()
            .zip(labels)
            .map(|((page, rect, t), label)| HintItem { page, rect, label, target: Target::Page(0, None), pv: Some(t) })
            .collect();
        self.overlay = Overlay::Hints(Hints { typed: String::new(), items });
    }

    /// Hand text to the clipboard through `wl-copy`; the helper is reaped on its own thread.
    fn to_clipboard(&mut self, text: String) {
        use std::io::Write;
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        match std::process::Command::new("wl-copy").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() {
            Ok(mut child) => {
                if let Some(mut si) = child.stdin.take() {
                    let _ = si.write_all(text.as_bytes());
                }
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                self.msg("Copied to clipboard".into());
            }
            Err(e) => self.err(format!("wl-copy: {e}")),
        }
    }

    // ---- keys ---------------------------------------------------------------------------

    fn on_key(&mut self, token: String, ch: Option<char>, el: &ActiveEventLoop) {
        let token = if token == "<C-CR>" && !matches!(&self.overlay, Overlay::Pick(p) if p.kind == PickKind::Browse) { "<CR>".to_string() } else { token };
        self.message = None;
        self.flash = None;
        self.unpresent = None;
        if self.present.is_some() {
            self.present_key(&token, ch);
            return;
        }
        if let (Some(set), Overlay::None) = (self.mark_prompt.take(), &self.overlay) {
            match ch.filter(|c| c.is_ascii_alphabetic()) {
                Some(c) => self.exec(Command::Mark(set, c), None, el),
                None => self.err("Not a mark name".into()),
            }
            self.redraw();
            return;
        }
        // a popup opened from the list takes the keys first
        if self.popup.as_ref().is_some_and(|p| !p.hover) && matches!(self.overlay, Overlay::List(_)) {
            if let Some((cmd, count)) = self.keys.feed(&self.keymap, Mode::Popup, &token) {
                self.exec(cmd, count, el);
            }
            self.redraw();
            return;
        }
        match &mut self.overlay {
            Overlay::List(l) => {
                let Some(pv) = &self.pv else {
                    self.overlay = Overlay::None;
                    return;
                };
                let tg = &pv.targets;
                match token.as_str() {
                    "<Esc>" => self.overlay = Overlay::None,
                    "<C-u>" => {
                        l.query.clear();
                        l.sel = 0;
                        l.scroll = 0;
                    }
                    "<BS>" => l.backspace(),
                    "<Down>" | "<C-n>" => l.move_sel(1, tg),
                    "<Up>" | "<C-p>" => l.move_sel(-1, tg),
                    "<PgDn>" | "<C-d>" => l.move_sel(10, tg),
                    "<PgUp>" => l.move_sel(-10, tg),
                    "<CR>" => {
                        if let Some(id) = l.current(tg) {
                            let t = tg[id as usize].clone();
                            self.overlay = Overlay::None;
                            self.jumps.push(self.sy);
                            self.goto_page_y(t.page as usize, Some(t.rect[1]));
                        }
                    }
                    "<Tab>" => {
                        if let Some(id) = l.current(tg) {
                            self.open_popup(id, None, false);
                        }
                    }
                    "<Space>" if l.query.is_empty() => {
                        if let Some(id) = l.current(tg) {
                            self.open_popup(id, None, false);
                        }
                    }
                    _ => {
                        if let Some(c) = ch.filter(|c| !c.is_control()) {
                            l.type_char(c);
                        }
                    }
                }
            }
            Overlay::Pick(pk) if pk.kind == PickKind::Browse => {
                self.browse_key(token, ch, el);
            }
            Overlay::Pick(pk) => match token.as_str() {
                "<Esc>" => self.overlay = Overlay::None,
                "<C-u>" => pk.clear_query(),
                "<C-x>" if pk.kind == PickKind::Highlights => self.hlist_delete_current(),
                "<BS>" => pk.backspace(),
                "<Down>" | "<C-n>" => pk.move_sel(1),
                "<Up>" | "<C-p>" => pk.move_sel(-1),
                "<PgDn>" | "<C-d>" => pk.move_sel(10),
                "<PgUp>" => pk.move_sel(-10),
                "<CR>" => {
                    let act = pk.current().map(|i| i.act.clone());
                    self.overlay = Overlay::None; // drops the item list
                    if let Some(a) = act {
                        self.run_act(a, el);
                    }
                }
                _ => {
                    if let Some(c) = ch.filter(|c| !c.is_control()) {
                        pk.type_char(c);
                    }
                }
            },
            Overlay::None => {
                if self.pin.as_ref().is_some_and(|p| p.focus) && self.mode == Mode::Normal && !self.in_float {
                    self.pin_key(&token, el);
                } else if let (Some(d @ '1'..='4'), true, true) = (ch, self.sel.is_some(), self.mode == Mode::Normal && self.keys.display().is_empty()) {
                    // colour of the active selection
                    self.exec(Command::HlColor(d as u8 - b'0'), None, el);
                } else if let Some((cmd, count)) = self.keys.feed(&self.keymap, self.mode, &token) {
                    self.exec(cmd, count, el);
                }
            }
            Overlay::Input(_) => self.input_key(&token, ch, el),
            Overlay::Help(h) => {
                let rows = self.help_rows as i32;
                match token.as_str() {
                    "<Esc>" | "<F1>" => self.overlay = Overlay::None,
                    "<C-u>" if !h.query.is_empty() => h.query.clear(),
                    "<BS>" => h.backspace(),
                    "<Down>" => h.scroll_by(1, self.help_rows),
                    "<Up>" => h.scroll_by(-1, self.help_rows),
                    "<PgDn>" | "<C-d>" => h.scroll_by(rows / 2, self.help_rows),
                    "<PgUp>" | "<C-u>" => h.scroll_by(-rows / 2, self.help_rows),
                    "<Home>" => h.scroll = 0,
                    _ => match ch {
                        Some('j') if h.query.is_empty() => h.scroll_by(1, self.help_rows),
                        Some('k') if h.query.is_empty() => h.scroll_by(-1, self.help_rows),
                        Some(c) => h.type_char(c),
                        None => {}
                    },
                }
            }
            Overlay::Hints(h) => {
                if token == "<Esc>" {
                    self.overlay = Overlay::None;
                } else if let Some(c) = ch {
                    h.typed.push(c);
                    let typed = h.typed.clone();
                    if let Some(i) = h.items.iter().position(|i| i.label == typed) {
                        let t = h.items[i].target.clone();
                        let pv = h.items[i].pv;
                        let (hint_page, hint_rect) = (h.items[i].page, h.items[i].rect);
                        self.overlay = Overlay::None;
                        match pv {
                            Some(id) => self.open_popup(id, Some((hint_page, hint_rect)), false),
                            None => self.follow(&t),
                        }
                    } else if !h.items.iter().any(|i| i.label.starts_with(&typed)) {
                        self.overlay = Overlay::None;
                    }
                }
            }
        }
        self.redraw();
    }

    fn input_key(&mut self, token: &str, ch: Option<char>, el: &ActiveEventLoop) {
        let Overlay::Input(bar) = &mut self.overlay else { return };
        let prefix = bar.prefix;
        let mut changed = false;
        match token {
            "<Esc>" => {
                self.overlay = Overlay::None;
                if prefix != ':' {
                    self.sy = self.pre_search_sy;
                    self.start_search(String::new(), true);
                }
                return;
            }
            "<CR>" => {
                let text = bar.string();
                self.overlay = Overlay::None;
                self.hist.push(prefix, &text);
                if prefix == ':' {
                    match keys::parse(&text) {
                        Ok(c) => self.exec(c, None, el),
                        Err(e) => self.err(e),
                    }
                } else {
                    let fwd = prefix == '/';
                    let same = self.search.as_ref().is_some_and(|s| s.query == text && s.forward == fwd);
                    if !(self.cfg.incremental_search && same) {
                        self.start_search(text, fwd);
                    }
                }
                return;
            }
            "<BS>" => {
                if bar.text.is_empty() {
                    self.overlay = Overlay::None;
                    return;
                }
                bar.backspace();
                changed = true;
            }
            "<Del>" => {
                bar.delete();
                changed = true;
            }
            "<Left>" => bar.left(),
            "<Right>" => bar.right(),
            "<Home>" | "<C-a>" => bar.home(),
            "<End>" | "<C-e>" => bar.end(),
            "<C-w>" => {
                bar.ctrl_w();
                changed = true;
            }
            "<C-u>" => {
                bar.ctrl_u();
                changed = true;
            }
            "<Up>" => {
                bar.history(&mut self.hist, true);
                changed = true;
            }
            "<Down>" => {
                bar.history(&mut self.hist, false);
                changed = true;
            }
            "<Tab>" => bar.tab(),
            "<C-v>" | "<S-Insert>" | "<MiddlePaste>" => {
                if let Some(t) = read_clipboard(token == "<MiddlePaste>") {
                    bar.paste(&t);
                    changed = true;
                }
            }
            _ => {
                if let Some(c) = ch.filter(|c| !c.is_control()) {
                    bar.insert(c);
                    changed = true;
                }
            }
        }
        if changed && prefix != ':' && self.cfg.incremental_search {
            let q = bar.string();
            self.start_search(q, prefix == '/');
        }
    }

    // ---- responses ----------------------------------------------------------------------

    fn on_opened(&mut self, r: Result<Vec<(f32, f32)>, String>) {
        let pending = self.opening.take();
        let again = std::mem::take(&mut self.reload_again);
        match r {
            Err(e) => {
                // a failed reload leaves the old document and view alone (the renderer did not touch them)
                if pending.as_ref().is_some_and(|p| p.1.is_some()) {
                    self.err(format!("Reload failed, keeping the old view: {e}"));
                } else {
                    self.err(e);
                }
            }
            Ok(sizes) => {
                let keep = pending.as_ref().and_then(|p| p.1);
                if let Some((path, _)) = pending {
                    self.name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    self.path = path;
                }
                // a new content key: the old analysis, previews and image decisions belong to the old file
                self.refresh_key();
                self.layout = self.make_layout(sizes);
                self.links.clear();
                self.links_pending.clear();
                self.search = None;
                self.highlight = false;
                self.mode = Mode::Normal;
                self.cancel_job();
                self.analysis = None;
                self.auto_items.clear();
                self.outline_items.clear();
                self.index = Index::default();
                self.pv = None;
                self.pv_refs.clear();
                self.popup = None;
                self.hover.cancel();
                self.invalidate(true);
                self.title_page = usize::MAX;
                match keep {
                    Some((page, y)) => {
                        // same page, same offset in it, same zoom and horizontal scroll
                        self.sy = self.scroll_for(page.min(self.layout.len() as u32 - 1), y);
                    }
                    None => {
                        self.sx = 0.0;
                        self.sy = 0.0;
                    }
                }
                self.clamp_scroll();
                self.start_analysis(false, false);
                if keep.is_none() {
                    self.jumps = Jumplist::default();
                    self.restore_state();
                    if let Some((page, y)) = self.open_goto.take() {
                        self.sy = self.scroll_for(page, y);
                        self.clamp_scroll();
                    }
                    self.msg(format!("Opened {}", self.name));
                } else {
                    self.msg("Reloaded".into());
                }
                self.sync_info();
                self.sync_watch();
            }
        }
        if again {
            self.start_reload();
        }
    }

    // ---- painting -----------------------------------------------------------------------

    /// Tiles intersecting the view, with their screen positions.
    fn visible_tiles(&self) -> Vec<Placed> {
        let s = self.scale();
        let (_, vh_pt) = self.vp_pt();
        let vh = self.doc_h() as i64;
        let mut out = Vec::new();
        for p in self.shown_pages(vh_pt) {
            let (w, h) = page_px(self.layout.size(p), s);
            let (strip, n) = tile_grid(w, h);
            let (px, py) = self.page_origin(p);
            for t in 0..n {
                let ty = py + (t * strip) as i64;
                let th = (strip.min(h - t * strip)) as i64;
                if ty < vh && ty + th > 0 {
                    out.push(Placed { key: TileKey { page: p as u32, scale: self.scale_key(), tile: t }, x: px, y: ty });
                }
            }
        }
        out
    }

    fn tile_count(&self, page: usize) -> u32 {
        let (w, h) = page_px(self.layout.size(page), self.scale());
        tile_grid(w, h).1
    }

    /// One tile before the first and after the last visible tile.
    fn neighbours(&self, vis: &[Placed]) -> Vec<TileKey> {
        let (Some(first), Some(last)) = (vis.first(), vis.last()) else { return vec![] };
        let mut out = Vec::new();
        let (p, t) = (first.key.page, first.key.tile);
        if t > 0 {
            out.push(TileKey { tile: t - 1, ..first.key });
        } else if p > 0 {
            let pp = p - 1;
            out.push(TileKey { page: pp, tile: self.tile_count(pp as usize) - 1, ..first.key });
        }
        let (p, t) = (last.key.page, last.key.tile);
        if t + 1 < self.tile_count(p as usize) {
            out.push(TileKey { tile: t + 1, ..last.key });
        } else if (p as usize) + 1 < self.layout.len() {
            out.push(TileKey { page: p + 1, tile: 0, ..last.key });
        }
        out
    }

    fn paint(&mut self) {
        let Some(window) = self.window.clone() else { return };
        let size = window.inner_size();
        self.vp = (self.view_w(size.width), size.height);
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return };
        self.clamp_scroll();

        let vis = self.visible_tiles();
        let mut wanted: Vec<TileKey> = vis.iter().map(|p| p.key).collect();
        let shown = wanted.clone();
        self.cache.set_pinned(self.in_float as usize, &shown);
        if let Some(pr) = &self.present {
            // a presentation prefetches the next page only
            let next = pr.page + 1;
            if next < self.layout.len() {
                wanted.extend((0..self.tile_count(next)).map(|t| TileKey { page: next as u32, scale: self.scale_key(), tile: t }));
            }
        } else if !self.in_float {
            wanted.extend(self.neighbours(&vis)); // the small float window only keeps what it shows
        }
        if self.in_float {
            self.wanted_float = wanted.clone();
        } else {
            self.wanted_main = wanted.clone();
        }
        self.sync_wanted();
        self.pin_prepare();
        let gen = self.render.gen.load(Ordering::Relaxed);
        let recolor = self.applied.recolor.with_enabled(self.cfg.recolor.enabled);
        for k in wanted.iter().filter(|_| !self.zoom_hold) {
            if self.cache.wants(k) && self.pending.insert(*k) {
                let _ = self.render.req_tx.send(Cmd::Tile(Request { key: *k, gen, recolor }));
            }
        }
        for k in &wanted {
            self.cache.get(k); // keep neighbours fresh in the LRU
        }
        self.request_links();

        // Everything that needs &self before the surface is borrowed.
        let s = self.scale();
        let doc_h = self.doc_h() as i64;
        let mut hl: Vec<(i32, i32, i32, i32, bool)> = Vec::new();
        if let (true, Some(sr)) = (self.highlight, &self.search) {
            for p in self.shown_pages(self.vp_pt().1) {
                let (ox, oy) = self.page_origin(p);
                for hit in sr.on_page(p as u32) {
                    let r = hit.rect;
                    hl.push((
                        (ox as f32 + r[0] * s) as i32,
                        (oy as f32 + r[1] * s) as i32,
                        ((r[2] - r[0]) * s).ceil() as i32,
                        ((r[3] - r[1]) * s).ceil() as i32,
                        sr.cur == Some(*hit),
                    ));
                }
            }
        }
        if let Some((fp, r)) = self.flash {
            let (ox, oy) = self.page_origin(fp as usize);
            hl.push(((ox as f32 + r[0] * s) as i32, (oy as f32 + r[1] * s) as i32, ((r[2] - r[0]) * s).ceil() as i32, ((r[3] - r[1]) * s).ceil() as i32, true));
        }
        let marks = self.mark_rects();
        let mut hint_draw: Vec<(i32, i32, String, usize)> = Vec::new();
        if let Overlay::Hints(hs) = &self.overlay {
            for it in &hs.items {
                if !it.label.starts_with(&hs.typed) {
                    continue;
                }
                let (ox, oy) = self.page_origin(it.page as usize);
                hint_draw.push(((ox as f32 + it.rect[0] * s) as i32, (oy as f32 + it.rect[1] * s) as i32, it.label.clone(), hs.typed.len()));
            }
        }
        let name = self.name.clone();
        let msg = self.message.clone();
        let pending_keys = self.keys.display();
        let page = self.current_page();
        let printed = self.analysis.as_ref().and_then(|a| a.page_map.pdf_to_printed(page as u32));
        let profile = self.profile_active.clone().filter(|n| n != "normal");
        let total = self.layout.len();
        let zoom_pct = (self.zoom * 100.0).round() as u32;
        let pin_focus = self.pin.as_ref().is_some_and(|p| p.focus) && !self.in_float;
        let mode_name = match (&self.overlay, self.mode) {
            _ if pin_focus => "PIN",
            (Overlay::Help(_), _) => "HELP",
            (Overlay::Hints(_), _) => "HINTS",
            (Overlay::List(_), _) => "PREVIEWS",
            (Overlay::Pick(p), _) => match p.kind {
                PickKind::Bookmarks => "BOOKMARKS",
                PickKind::Recent => "RECENT",
                PickKind::Palette => "PALETTE",
                PickKind::Highlights => "HIGHLIGHTS",
                PickKind::Chem => "CHEMISTRY",
                PickKind::Browse => "BROWSE",
            },
            (_, Mode::Popup) => "PREVIEW",
            (_, Mode::Index) => "INDEX",
            _ => "NORMAL",
        };
        let job_text = self.job_status.clone();
        let index_auto = self.index_auto;
        let search_pos = self.search.as_ref().map(|s| (s.index().map_or(0, |i| i + 1), s.hits.len(), s.done));
        let panel_bg = if self.cfg.preview_bg_set { self.cfg.preview_bg } else { crate::ui::theme().popup };
        let bar_visible = self.cfg.statusbar && !self.in_float && !self.float_solo && self.present.is_none();
        let bg = if self.present.is_some() { premultiply(self.cfg.presentation_bg) } else { self.bg };
        let shot = self.shot.take();

        let Some(surface) = self.surface.as_mut() else { return };
        if surface.resize(w, h).is_err() {
            return;
        }
        let Ok(mut buf) = surface.buffer_mut() else { return };
        buf.fill(bg);
        let mut cv = Canvas { buf: &mut buf, w: size.width as i32, h: size.height as i32 };
        for p in &vis {
            match self.cache.get(&p.key) {
                Some(t) => cv.blit(t.w as i64, t.h as i64, &t.data, p.x, p.y, doc_h),
                None => fallback(&mut cv, &self.cache, &self.layout, p, doc_h),
            }
        }
        for &(x, y, ww, hh, cur) in &hl {
            let c = if cur { pm(CUR_HIT_COLOR, 0x90) } else { pm(HIT_COLOR, 0x55) };
            cv.fill_rect(x, y, ww, hh, c);
        }

        for &(x, y, ww, hh, c) in &marks {
            cv.fill_rect(x, y, ww, hh, c);
        }

        if let (Some(p), false, Some(win_w)) = (&self.pin, self.in_float, Some(size.width as i32)) {
            let rect = (self.vp.0 as i32, 0, win_w - self.vp.0 as i32, doc_h as i32);
            let focus = if p.focus { pm(crate::ui::theme().line, 0xff) } else { pm(crate::ui::dim(), 0x80) };
            crate::ui::pin::draw(&mut cv, &mut self.cache, p, &self.layout, rect, bg, focus);
        }

        let full_w = cv.w;
        let mut help_rows = None;
        let mut index_rows = None;
        if let Some(t) = self.text.as_mut() {
            let bar = if bar_visible { statusbar::height(t) } else { 0 };
            for (x, y, label, typed) in &hint_draw {
                let lw = t.width(label) + 6;
                let th = crate::ui::theme();
                cv.fill_rect(*x, *y, lw, t.line_h, pm(th.hint_bg, 0xf0));
                t.draw(&mut cv, *x + 3, *y, &label[*typed..], th.hint_fg, lw);
            }
            if let Overlay::Help(hp) = &self.overlay {
                help_rows = Some(crate::ui::help::draw(&mut cv, t, hp, bar));
            } else if let (Overlay::List(l), Some(pv)) = (&mut self.overlay, &self.pv) {
                plist::draw(&mut cv, t, l, &pv.targets, self.analysis.as_ref().map(|a| &a.page_map), bar);
            } else if let Overlay::Pick(p) = &mut self.overlay {
                pick::draw(&mut cv, t, p, bar);
            } else if self.mode == Mode::Index {
                index_rows = Some(index::draw(&mut cv, t, &mut self.index, index_auto, self.analysis.as_ref().map(|a| &a.page_map), bar));
            }
            if let Some(p) = self.popup.as_mut() {
                popup::draw(&mut cv, t, p, bar, panel_bg);
            }
            if bar_visible {
                let st = Status {
                    name: &name,
                    message: msg.as_ref().map(|(m, e)| (m.as_str(), *e)),
                    page: page + 1,
                    printed: printed.as_deref(),
                    profile: profile.as_deref(),
                    total,
                    zoom_pct,
                    mode: mode_name,
                    pending: &pending_keys,
                    job: job_text.as_deref(),
                    search: search_pos,
                };
                statusbar::draw(&mut cv, t, &st);
            } else if let (Some((m, e)), false) = (&msg, matches!(self.overlay, Overlay::Input(_))) {
                let y = cv.h - t.line_h - 4;
                cv.fill_rect(0, y, cv.w, t.line_h + 4, crate::ui::bar_bg());
                t.draw(&mut cv, 8, y + 2, m, if *e { crate::ui::err() } else { fg() }, full_w - 16);
            }
            if let Overlay::Input(bar_in) = &self.overlay {
                let y = cv.h - t.line_h - 6;
                cv.fill_rect(0, y, cv.w, t.line_h + 6, crate::ui::input_bg());
                let cw = t.width("M").max(1);
                let pre = bar_in.prefix.to_string();
                let mut x = t.draw(&mut cv, cw, y + 3, &pre, crate::ui::accent(), full_w);
                let before: String = bar_in.text[..bar_in.cursor].iter().collect();
                let after: String = bar_in.text[bar_in.cursor..].iter().collect();
                x = t.draw(&mut cv, x, y + 3, &before, fg(), full_w);
                cv.fill_rect(x, y + 3, cw, t.line_h, pm(fg(), 0xa0));
                t.draw(&mut cv, x, y + 3, &after, fg(), full_w);
            }
        }
        if let Some(path) = shot {
            // developer aid (STRATA_DEBUG): the frame as a PPM, premultiplied colours over black
            let mut out = format!("P6\n{} {}\n255\n", size.width, size.height).into_bytes();
            out.extend(buf.iter().flat_map(|px| [(px >> 16) as u8, (px >> 8) as u8, *px as u8]));
            let _ = std::fs::write(path, out);
        }
        let _ = window.pre_present_notify();
        let _ = buf.present();
        if !self.blur_ready {
            self.blur_ready = true;
            self.sync_blur();
        }
        if self.float_solo {
            self.place_float();
        }
        if let Some(r) = help_rows {
            self.help_rows = r;
        }
        if let Some(r) = index_rows {
            self.index_rows = r;
        }

        if page != self.title_page && !self.in_float && !self.float_solo {
            self.title_page = page;
            if let Ok(mut i) = self.info.lock() {
                i.page = page as u32 + 1;
            }
            window.set_title(&format!("strata — {} [{}/{}]", self.name, page + 1, self.layout.len()));
        }
    }

    fn request_links(&mut self) {
        let (_, vh) = self.vp_pt();
        let vis = self.shown_pages(vh);
        if self.links.len() > 40 {
            let (a, b) = (*vis.start() as i64, *vis.end() as i64);
            self.links.retain(|&p, _| (p as i64) >= a - 10 && (p as i64) <= b + 10);
        }
        for p in vis {
            let p = p as u32;
            if !self.links.contains_key(&p) && self.links_pending.insert(p) {
                let _ = self.render.req_tx.send(Cmd::Links(p));
            }
        }
    }
}

/// Draw a stale tile (cached at another scale) scaled to stand in for a missing one.
fn fallback(cv: &mut Canvas, cache: &TileCache, layout: &Layout, p: &Placed, doc_h: i64) {
    let k = p.key;
    let Some(old) = cache.nearest_scale(k.page, k.scale) else { return };
    let size = layout.size(k.page as usize);
    let (s_new, s_old) = (k.scale as f32 / 1000.0, old as f32 / 1000.0);
    let (w, h) = page_px(size, s_new);
    let (strip, _) = tile_grid(w, h);
    let (ow, oh) = page_px(size, s_old);
    let (ostrip, _) = tile_grid(ow, oh);
    let r = s_old / s_new;
    let th = strip.min(h - k.tile * strip) as i64;
    let (y0, y1) = (p.y.max(0), (p.y + th).min(doc_h).min(cv.h as i64));
    let (x0, x1) = (p.x.max(0), (p.x + w as i64).min(cv.w as i64));
    for y in y0..y1 {
        let src_row = (((k.tile * strip) as i64 + (y - p.y)) as f32 * r) as u32;
        let ti = src_row / ostrip;
        let key = TileKey { page: k.page, scale: old, tile: ti };
        let Some(t) = cache.peek(&key) else { continue };
        let ly = (src_row - ti * ostrip) as usize;
        if ly >= t.h as usize || t.w == 0 {
            continue;
        }
        let row = &t.data[ly * t.w as usize..(ly + 1) * t.w as usize];
        for x in x0..x1 {
            let sx = (((x - p.x) as f32 * r) as usize).min(t.w as usize - 1);
            let i = (y * cv.w as i64 + x) as usize;
            cv.buf[i] = over(row[sx], cv.buf[i]);
        }
    }
}

/// Clipboard (or the primary selection) via `wl-paste`, one blocking read with a 500 ms timeout.
fn read_clipboard(primary: bool) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("wl-paste");
    cmd.arg("--no-newline");
    if primary {
        cmd.arg("-p");
    }
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.by_ref().take(64 * 1024).read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    match rx.recv_timeout(std::time::Duration::from_millis(500)) {
        Ok(buf) => {
            let _ = child.wait();
            Some(String::from_utf8_lossy(&buf).into_owned()).filter(|s| !s.is_empty())
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

fn key_input(ev: &KeyEvent, m: &ModifiersState) -> Option<(String, Option<char>)> {
    let (ctrl, shift) = (m.control_key(), m.shift_key());
    Some(match &ev.logical_key {
        Key::Named(n) => {
            let t = match n {
                NamedKey::Space if shift => "<S-Space>",
                NamedKey::Space => "<Space>",
                NamedKey::Enter if ctrl => "<C-CR>",
                NamedKey::Enter => "<CR>",
                NamedKey::Tab if ctrl => "<C-i>",
                NamedKey::Tab => "<Tab>",
                NamedKey::Escape => "<Esc>",
                NamedKey::Backspace => "<BS>",
                NamedKey::Delete => "<Del>",
                NamedKey::Insert if shift => "<S-Insert>",
                NamedKey::ArrowUp => "<Up>",
                NamedKey::ArrowDown => "<Down>",
                NamedKey::ArrowLeft => "<Left>",
                NamedKey::ArrowRight => "<Right>",
                NamedKey::Home => "<Home>",
                NamedKey::End => "<End>",
                NamedKey::PageUp => "<PgUp>",
                NamedKey::PageDown => "<PgDn>",
                NamedKey::F1 => "<F1>",
                NamedKey::F5 => "<F5>",
                _ => return None,
            };
            (t.to_string(), if matches!(n, NamedKey::Space) && !ctrl { Some(' ') } else { None })
        }
        Key::Character(c) if ctrl => (format!("<C-{}>", c.to_lowercase()), None),
        Key::Character(c) => (c.to_string(), c.chars().next()),
        _ => return None,
    })
}

impl ApplicationHandler<()> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = if self.float_solo {
            Window::default_attributes()
                .with_title("strata-float")
                .with_transparent(true)
                .with_inner_size(LogicalSize::new(self.cfg.float_width as f64, self.cfg.float_height as f64))
                .with_name("strata-float", "strata-float")
        } else {
            Window::default_attributes()
                .with_title(format!("strata — {}", self.name))
                .with_transparent(true)
                .with_inner_size(LogicalSize::new(900.0, 1000.0))
                .with_name("strata", "strata")
        };
        let window = Arc::new(el.create_window(attrs).expect("create window"));
        let ctx = Context::new(window.clone()).expect("softbuffer context");
        self.surface = Some(Surface::new(&ctx, window.clone()).expect("softbuffer surface"));
        self.dpi = window.scale_factor() as f32;
        let sz = window.inner_size();
        self.vp = (sz.width, sz.height);
        self.main_sid = surface_id(&*window);
        self.pinch_thread = crate::pinch::spawn(&*window, self.ext_tx.clone(), self.proxy.clone());
        self.window = Some(window);
        self.sync_watch();
        self.applied.font.1 = 0.0; // re-apply font size at the real dpi
        self.apply_config();
        if self.float_solo {
            self.exec(Command::FitWidth, None, el);
            if let Some(p) = self.start_page.take() {
                self.goto_page(p.max(1) as usize - 1);
            }
        } else if !self.restore_state() {
            self.exec(Command::FitWidth, None, el);
        }
        if let Some((f, l, c)) = self.start_synctex.take() {
            self.synctex_view(&f, l, c);
        }
        self.start_analysis(false, false);
    }

    /// The only timer in the program: armed while a hover is pending, otherwise `Wait`.
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let now = Instant::now();
        let mut until = None;
        // a zoom gesture that paused: now render the tiles for the new scale
        if let Some(d) = self.zoom_settle {
            if now >= d {
                self.zoom_settle = None;
                self.zoom_hold = false;
                self.redraw_all();
            } else {
                until = Some(d);
            }
        }
        match self.hover.poll(now) {
            popup::Poll::Fire => {
                self.hover_fire();
            }
            popup::Poll::Wait(d) => until = Some(until.map_or(d, |u: Instant| u.min(d))),
            popup::Poll::Idle => {}
        }
        el.set_control_flow(until.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }

    fn user_event(&mut self, el: &ActiveEventLoop, _: ()) {
        while let Ok(e) = self.ext_rx.try_recv() {
            self.on_ext(e, el);
        }
        let cur = self.render.gen.load(Ordering::Relaxed);
        let mut changed = false;
        let mut tiles = false;
        while let Ok(r) = self.render.resp_rx.try_recv() {
            changed = true;
            match r {
                Response::Tile { key, gen, tile } if gen == cur => {
                    self.pending.remove(&key);
                    if let Some(f) = self.float.as_mut() {
                        f.pending.remove(&key);
                    }
                    if let Some(p) = self.pin.as_mut() {
                        p.pending.remove(&key);
                    }
                    self.cache.insert(key, tile);
                    tiles = true;
                }
                Response::Tile { .. } => {}
                Response::Skipped { key } => {
                    self.pending.remove(&key);
                    if let Some(p) = self.pin.as_mut() {
                        p.pending.remove(&key);
                    }
                }
                Response::Hits { id, page, rects } => {
                    let hit = match self.search.as_mut() {
                        Some(s) if s.id == id => {
                            s.add(page, &rects);
                            if s.await_first {
                                s.await_first = false;
                                s.step(s.forward)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    if let Some(h) = hit {
                        self.jumps.push(self.sy); // the first hit of a search: Ctrl-o returns here
                        self.jump_to_hit(h);
                    }
                }
                Response::SearchDone { id } => {
                    if let Some(s) = self.search.as_mut().filter(|s| s.id == id) {
                        s.done = true;
                        if s.hits.is_empty() {
                            let q = s.query.clone();
                            self.err(format!("Pattern not found: {q}"));
                        }
                    }
                }
                Response::Links { page, links } => {
                    self.links_pending.remove(&page);
                    self.links.insert(page, links);
                }
                Response::Preview { id, tile } => {
                    if let Some(p) = self.popup.as_mut().filter(|p| p.id == id) {
                        if debug() {
                            eprintln!("popup {} rendered {}x{} px, hover={}", p.title, tile.w, tile.h, p.hover);
                        }
                        p.tile = Some(tile);
                    }
                }
                Response::PageChars { page, chars } => self.on_page_chars(page, chars),
                Response::Snip { png, text, .. } => self.on_snip(png, text),
                Response::Text(t) => {
                    if std::mem::take(&mut self.yank_pending) {
                        self.to_clipboard(t);
                    }
                }
                Response::Outline(items) => {
                    self.outline_items = items;
                    self.refresh_index();
                }
                Response::Opened(r) => self.on_opened(r),
                Response::ImageToggled(r) => self.on_image_toggled(r),
            }
        }
        while let Ok((id, m)) = self.worker_rx.try_recv() {
            changed = true;
            self.on_worker(id, m);
        }
        if tiles {
            let vis = self.visible_tiles();
            if vis.iter().all(|p| self.cache.contains(&p.key)) {
                FIRST_TILE.call_once(|| {
                    if debug() {
                        eprintln!("strata: first complete frame after {:?}", START.get().map(|t| t.elapsed()).unwrap_or_default());
                    }
                });
                let mut scales = vec![self.scale_key()];
                scales.extend(self.float_scale_key());
                scales.extend(self.pin_scale_key());
                self.cache.retain_scales(&scales);
            }
        }
        if changed {
            self.redraw_all();
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, ev: WindowEvent) {
        if self.float.as_ref().and_then(|f| f.window.as_ref()).is_some_and(|w| w.id() == id) {
            return self.float_event(el, ev);
        }
        match ev {
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Focused(false) => self.save_state(),
            WindowEvent::RedrawRequested => self.paint(),
            WindowEvent::Resized(sz) => {
                self.vp = (self.view_w(sz.width), sz.height);
                if self.present.is_some() {
                    self.present_fit();
                } else if let Some((z, x, y)) = self.unpresent.filter(|_| self.window.as_ref().is_some_and(|w| w.fullscreen().is_none())) {
                    // back to the pre-presentation window size: the saved view, exactly
                    self.unpresent = None;
                    (self.zoom, self.sx, self.sy) = (z, x, y);
                    self.invalidate(false);
                }
                self.redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.dpi = scale_factor as f32;
                self.invalidate(false);
                self.apply_config();
            }
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x, position.y);
                self.mouse_move();
                self.update_hover();
            }
            WindowEvent::CursorLeft { .. } => {
                self.hover.cancel();
                if self.popup.as_ref().is_some_and(|p| p.hover) {
                    self.popup = None;
                    self.redraw();
                }
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button, .. } if self.present.is_some() => self.mouse_button(button),
            WindowEvent::MouseWheel { .. } if self.present.is_some() => {}
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                if matches!(self.overlay, Overlay::None) && self.mode == Mode::Normal {
                    if self.mods.control_key() && self.cfg.synctex {
                        self.synctex_edit();
                    } else {
                        self.mouse_press();
                    }
                }
            }
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Left, .. } => {
                self.mouse_release();
                self.redraw();
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Middle, .. } if matches!(self.overlay, Overlay::Input(_)) => {
                self.input_key("<MiddlePaste>", None, el);
                self.redraw();
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                if let Some((token, ch)) = key_input(&event, &self.mods) {
                    self.on_key(token, ch, el);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = self.wheel_notches(delta, self.dpi);
                let over_popup = self.popup.as_ref().is_some_and(|p| p.contains(self.cursor.0, self.cursor.1));
                let in_pane = self.in_pane();
                match &mut self.overlay {
                    _ if over_popup => {
                        if let Some(p) = self.popup.as_mut() {
                            p.scroll_by((-dy * self.cfg.wheel_step * self.dpi) as i32);
                        }
                    }
                    Overlay::None if self.pin.is_some() && (self.pin.as_ref().is_some_and(|p| p.focus) || in_pane) => {
                        self.pin_wheel(dx, dy, self.mods.control_key());
                    }
                    Overlay::List(l) => {
                        if let Some(pv) = &self.pv {
                            l.move_sel(-(dy * 3.0) as i32, &pv.targets);
                        }
                    }
                    Overlay::Pick(p) => p.move_sel(-(dy * 3.0) as i32),
                    Overlay::Help(h) => h.scroll_by(-(dy * 3.0) as i32, self.help_rows),
                    _ if self.mode == Mode::Index => {
                        if dy > 0.0 { self.index.up((dy * 3.0) as usize) } else { self.index.down((-dy * 3.0) as usize) }
                    }
                    _ if self.mods.control_key() => self.pinch_zoom(self.zoom * self.wheel_zoom_factor().powf(dy)),
                    _ => self.scroll_by(-dx * self.cfg.wheel_step * self.dpi, -dy * self.cfg.wheel_step * self.dpi),
                }
                self.redraw();
            }
            _ => {}
        }
    }
}

#[allow(dead_code)]
fn _assert_tile_send(_: Tile) {}

fn browse_item(e: browse::Entry) -> PickItem {
    if e.is_dir {
        let label = format!("{}/", e.name);
        return PickItem { label, detail: String::new(), right: "dir".into(), act: Act::Browse(e.path), group: Group::Plain, bonus: 0 };
    }
    let right = if e.mtime > 0 { ago(e.mtime) } else { String::new() };
    PickItem { label: e.name, detail: String::new(), right, act: Act::OpenPath(e.path), group: Group::Plain, bonus: 0 }
}

/// "3 h ago" style age for the recent-files list.
fn ago(t: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let d = (now - t).max(0);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86399 => format!("{} h ago", d / 3600),
        _ => format!("{} d ago", d / 86400),
    }
}

/// The wl_surface pointer of a window, as pinch events identify surfaces (0 when not Wayland).
fn surface_id(w: &impl raw_window_handle::HasWindowHandle) -> usize {
    match w.window_handle().map(|h| h.as_raw()) {
        Ok(raw_window_handle::RawWindowHandle::Wayland(h)) => h.surface.as_ptr() as usize,
        _ => 0,
    }
}
