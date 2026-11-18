//! Out-of-process whole-document analysis: `strata --analyze <file>` and `strata --write-index`.
//!
//! The child prints progress lines on stdout and writes its result to the cache directory, then
//! exits, so everything MuPDF accumulated while walking the document goes back to the OS.
//!
//!   `P <done> <total>`  progress     `S <text>`  status text
//!   `E <message>`       error        `D`         finished (result is in the cache)

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use mupdf::{Document, TextBlockContent, TextCharFlags, TextPageFlags};

use crate::cache::{self, Analysis, IndexEntry, IndexSource, OcrState};
use crate::heading::{self, size_key, Line};
use crate::pages::{self, Cand};
use crate::toc;
use crate::{imagemap, previews, pstore};
use crate::render::open_doc;

const TEXT_MIN_CHARS: usize = 20;
const SCAN_SAMPLES: usize = 10;
const REOPEN_EVERY: usize = 100;
const PROGRESS_EVERY: usize = 8;

pub(crate) fn say(s: &str) {
    let mut o = std::io::stdout().lock();
    // the viewer went away: stop quietly
    if writeln!(o, "{s}").and_then(|_| o.flush()).is_err() {
        std::process::exit(0);
    }
}

/// `--analyze FILE --images-only`: classify every image of the document that the viewer has not met yet
/// and merge the decisions into `images.bin` (the viewer's lazy entries and the user's overrides win).
fn image_job(file: &Path, cap_mb: u64) -> Result<(), String> {
    let dir = cache::dir_for(file).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    cache::touch(&dir);
    cache::evict(&cache::cache_root(), &dir, cap_mb.saturating_mul(1 << 20));
    let _lock = cache::lock(&dir, || say("S waiting for another strata instance...")).map_err(|e| format!("lock: {e}"))?;
    let mut map = imagemap::ImageMap::load(&dir);
    if map.is_complete() {
        return Ok(());
    }
    let mut doc = open_doc(&file.to_path_buf())?;
    let n = doc.page_count().map_err(|e| e.to_string())? as usize;
    let cs = mupdf::Colorspace::device_rgb();
    say("S classifying images...");
    for p in 0..n {
        if p > 0 && p % REOPEN_EVERY == 0 {
            if let Ok(d) = open_doc(&file.to_path_buf()) {
                doc = d;
            }
        }
        if p % PROGRESS_EVERY == 0 {
            say(&format!("P {p} {n}"));
        }
        let Ok(page) = doc.load_page(p as i32) else { continue };
        let Ok(b) = page.bounds() else { continue };
        let area = (b.x1 - b.x0) * (b.y1 - b.y0);
        let ps = imagemap::placements(&page, p as u32);
        let scan_page = imagemap::is_scan_page(&ps, area);
        for pl in &ps {
            let known = map.class(pl.id);
            if scan_page || pl.area() > crate::recolor::SCAN_SHARE * area {
                // recolored whatever it contains, by geometry alone: no decoding, and nothing to
                // remember (a 1000-page scan would otherwise add thousands of useless entries)
            } else if !matches!(known, Some(c) if c != imagemap::Class::Scan) {
                map.set_verdict(pl.id, imagemap::classify(pl, &cs));
            }
        }
        drop(ps);
        drop(page);
        imagemap::empty_store();
        if p % 64 == 63 && map.is_dirty() {
            map.sync().map_err(|e| e.to_string())?;
        }
    }
    map.mark_complete();
    map.sync().map_err(|e| e.to_string())
}

/// One page of lines with their geometry, before gap analysis.
struct RawLine {
    text: String,
    size: f32,
    bold: bool,
    x0: f32,
    x1: f32,
    y0: f32,
    y1: f32,
}

struct PageInfo {
    chars: usize,
    /// Short lines only (headings are short); this is what the index pass keeps.
    short: Vec<Line>,
    hist: Vec<(u32, u64)>,
    /// Page-number candidates from the first and last two lines.
    edge: Vec<Cand>,
    /// Words with positions for the preview pass (only when previews are wanted).
    pin: Option<previews::PageIn>,
    links: Vec<pstore::RawLink>,
    size: (f32, f32),
}

/// Internal links of a page (destination page and y), for preview targets.
fn internal_links(page: &mupdf::Page, b: mupdf::Rect) -> Vec<pstore::RawLink> {
    let Ok(it) = page.links() else { return vec![] };
    it.filter_map(|l| {
        let d = l.dest?;
        let y = match d.kind {
            mupdf::DestinationKind::XYZ { top, .. } | mupdf::DestinationKind::FitH { top } | mupdf::DestinationKind::FitBH { top } => top.unwrap_or(0.0),
            mupdf::DestinationKind::FitR { top, .. } => top,
            _ => 0.0,
        };
        Some(pstore::RawLink { page: 0, rect: [l.bounds.x0 - b.x0, l.bounds.y0 - b.y0, l.bounds.x1 - b.x0, l.bounds.y1 - b.y0], dest_page: d.loc.page_number, dest_y: y })
    })
    .collect()
}

fn analyze_page(doc: &Document, p: usize, want: bool) -> Option<PageInfo> {
    let page = doc.load_page(p as i32).ok()?;
    let b = page.bounds().ok()?;
    let tp = page.to_text_page(if want { TextPageFlags::PRESERVE_IMAGES } else { TextPageFlags::empty() }).ok()?;
    let mut plines: Vec<previews::PLine> = Vec::new();
    let mut images: Vec<[f32; 4]> = Vec::new();
    let st = tp.structured();
    let mut raw: Vec<RawLine> = Vec::new();
    let mut hist: HashMap<u32, u64> = HashMap::new();
    let mut chars = 0;
    for block in &st.blocks {
        if let (true, TextBlockContent::Image { .. }) = (want, &block.content) {
            let r = [block.bounds.x0 - b.x0, block.bounds.y0 - b.y0, block.bounds.x1 - b.x0, block.bounds.y1 - b.y0];
            if (r[2] - r[0]) * (r[3] - r[1]) < 0.6 * (b.x1 - b.x0) * (b.y1 - b.y0) {
                images.push(r);
            }
        }
        let TextBlockContent::Text { lines } = &block.content else { continue };
        for l in lines {
            if want {
                plines.push(previews_line(l, b.x0, b.y0));
            }
            let mut sizes: HashMap<u32, usize> = HashMap::new();
            let (mut n, mut bold) = (0usize, 0usize);
            for c in l.chars.iter().filter(|c| !c.ch.is_whitespace()) {
                n += 1;
                bold += c.flags.contains(TextCharFlags::BOLD) as usize;
                *sizes.entry(size_key(c.size)).or_default() += 1;
            }
            if n == 0 {
                continue;
            }
            chars += n;
            let size_k = sizes.iter().max_by_key(|(_, &c)| c).map(|(&k, _)| k).unwrap_or(0);
            *hist.entry(size_k).or_default() += n as u64;
            let text = toc::squash_leaders(&l.text.split_whitespace().collect::<Vec<_>>().join(" "));
            raw.push(RawLine {
                text,
                size: size_k as f32 / 2.0,
                bold: bold * 2 > n,
                x0: l.bounds.x0 - b.x0,
                x1: l.bounds.x1 - b.x0,
                y0: l.bounds.y0 - b.y0,
                y1: l.bounds.y1 - b.y0,
            });
        }
    }
    let edge = {
        let mut order: Vec<&RawLine> = raw.iter().collect();
        order.sort_by(|a, b| a.y0.total_cmp(&b.y0));
        let k = order.len();
        let pick: Vec<&str> = order.iter().enumerate().filter(|(i, _)| *i < 2 || *i + 2 >= k).map(|(_, l)| l.text.as_str()).collect();
        pages::candidates(&pick)
    };
    let mut short = Vec::new();
    for (i, l) in raw.iter().enumerate() {
        if l.text.split(' ').count() > 14 || l.text.len() > 140 {
            continue;
        }
        let (mut above, mut below) = (1000f32, 1000f32);
        for (j, o) in raw.iter().enumerate() {
            if i == j || o.x1 < l.x0 || o.x0 > l.x1 {
                continue;
            }
            if o.y1 <= l.y0 + 0.5 {
                above = above.min(l.y0 - o.y1);
            } else if o.y0 >= l.y1 - 0.5 {
                below = below.min(o.y0 - l.y1);
            }
        }
        short.push(Line {
            page: p as u32,
            x0: l.x0,
            text: l.text.clone(),
            size: l.size,
            bold: l.bold,
            y0: l.y0,
            y1: l.y1,
            gap_above: above,
            gap_below: below,
        });
    }
    let (pin, links) = if want {
        let mut links = internal_links(&page, b);
        for l in &mut links {
            l.page = p as u32;
        }
        (Some(previews::PageIn { page: p as u32, w: b.x1 - b.x0, h: b.y1 - b.y0, lines: plines, images }), links)
    } else {
        (None, Vec::new())
    };
    Some(PageInfo { chars, short, hist: hist.into_iter().collect(), edge, pin, links, size: (b.x1 - b.x0, b.y1 - b.y0) })
}

/// Words of one text line with their horizontal extents.
fn previews_line(l: &mupdf::StructuredTextLine, ox: f32, oy: f32) -> previews::PLine {
    let mut words: Vec<previews::W> = Vec::new();
    let mut cur = String::new();
    let (mut x0, mut x1) = (f32::MAX, 0f32);
    let (mut size_sum, mut nchar, mut bold) = (0.0f32, 0usize, 0usize);
    for c in &l.chars {
        if c.ch.is_whitespace() {
            if !cur.is_empty() {
                words.push(previews::W { t: std::mem::take(&mut cur), x0: x0 - ox, x1: x1 - ox });
                x0 = f32::MAX;
                x1 = 0.0;
            }
            continue;
        }
        bold += c.flags.contains(TextCharFlags::BOLD) as usize;
        nchar += 1;
        size_sum += c.size;
        x0 = x0.min(c.quad.ul.x.min(c.quad.ll.x));
        x1 = x1.max(c.quad.ur.x.max(c.quad.lr.x));
        cur.push(c.ch);
    }
    if !cur.is_empty() {
        words.push(previews::W { t: cur, x0: x0 - ox, x1: x1 - ox });
    }
    previews::PLine {
        words,
        y0: l.bounds.y0 - oy,
        y1: l.bounds.y1 - oy,
        size: if nchar > 0 { size_sum / nchar as f32 } else { 10.0 },
        bold: bold * 2 > nchar,
    }
}

/// Scanned = most of ~10 evenly spread pages have (almost) no text.
fn detect_scanned(doc: &Document, n: usize) -> bool {
    let samples = n.min(SCAN_SAMPLES);
    let mut low = 0;
    for i in 0..samples {
        let p = if samples == 1 { 0 } else { i * (n - 1) / (samples - 1) };
        let chars = analyze_page(doc, p, false).map_or(0, |i| i.chars);
        low += (chars < TEXT_MIN_CHARS) as usize;
    }
    low * 2 > samples
}

fn ocrmypdf_bin() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let local = home.join(".local/bin/ocrmypdf");
    if local.exists() { local } else { PathBuf::from("ocrmypdf") }
}

/// Run ocrmypdf into `<cache>/ocr.pdf`. The original is never modified.
fn run_ocr(src: &Path, dir: &Path) -> Result<(), String> {
    let out = cache::ocr_path(dir);
    let tmp = dir.join("ocr.pdf.tmp");
    let log = dir.join("ocr.log");
    let jobs = (std::thread::available_parallelism().map_or(2, |n| n.get()) / 2).max(1);
    say("S OCR running...");
    let status = Command::new(ocrmypdf_bin())
        .args(["--skip-text", "--output-type", "pdf", "--optimize", "0", "-l", "eng", "--jobs"])
        .arg(jobs.to_string())
        .arg(src)
        .arg(&tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).map(Stdio::from).unwrap_or_else(|_| Stdio::null()))
        .status()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "ocrmypdf not found (pipx install ocrmypdf)".to_string()
            } else {
                format!("ocrmypdf: {e}")
            }
        })?;
    if !status.success() {
        let tail = std::fs::read_to_string(&log)
            .ok()
            .and_then(|t| t.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string()))
            .unwrap_or_default();
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("ocrmypdf failed ({status}): {tail}"));
    }
    std::fs::rename(&tmp, &out).map_err(|e| e.to_string())
}

/// SIGTERM (the viewer died, or cancelled us): take ocrmypdf and its workers down with us.
/// Only when we lead our own process group, i.e. were started by the viewer.
static GROUP_LEADER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    unsafe {
        if GROUP_LEADER.load(std::sync::atomic::Ordering::Relaxed) {
            libc::kill(0, libc::SIGKILL);
        }
        libc::_exit(143);
    }
}

fn install_term_handler() {
    unsafe {
        GROUP_LEADER.store(libc::getpgrp() == libc::getpid(), std::sync::atomic::Ordering::Relaxed);
        libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }
}

pub fn run(args: &[String]) -> ExitCode {
    let Some(file) = args.first().map(PathBuf::from) else {
        eprintln!("usage: strata --analyze <file> [--ocr] [--no-ocr] [--force] [--cache-max-mb N]");
        return ExitCode::from(2);
    };
    let flag = |f: &str| args.iter().any(|a| a == f);
    let cap_mb: u64 = args.iter().position(|a| a == "--cache-max-mb").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(2048);
    install_term_handler();
    // the viewer resolved the tools already: it passes the jar it found
    let jar = args.iter().position(|a| a == "--opsin-jar").and_then(|i| args.get(i + 1)).cloned().unwrap_or_default();
    let tools = if flag("--chem") { crate::chem::find_tools(&jar).ok() } else { None };
    let result = if flag("--images-only") { image_job(&file, cap_mb) } else { analyze(&file, flag("--ocr"), flag("--no-ocr"), flag("--force"), cap_mb, !flag("--no-previews"), tools) };
    match result {
        Ok(()) => {
            say("D");
            ExitCode::SUCCESS
        }
        Err(e) => {
            say(&format!("E {e}"));
            ExitCode::FAILURE
        }
    }
}

fn analyze(file: &Path, force_ocr: bool, no_ocr: bool, force: bool, cap_mb: u64, want: bool, chem: Option<crate::chem::Tools>) -> Result<(), String> {
    let dir = cache::dir_for(file).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    cache::touch(&dir);
    cache::evict(&cache::cache_root(), &dir, cap_mb.saturating_mul(1 << 20));
    // one analysis per document: a second viewer blocks here (no polling) until the first is done
    let _lock = cache::lock(&dir, || say("S waiting for another strata instance...")).map_err(|e| format!("lock: {e}"))?;
    if !force && !force_ocr && cache::load(&dir).is_some() {
        return Ok(());
    }
    let orig = open_doc(&file.to_path_buf())?;
    let n = orig.page_count().map_err(|e| e.to_string())? as usize;
    let scanned = detect_scanned(&orig, n);

    let ocr_file = cache::ocr_path(&dir);
    let mut ocr = OcrState::NotNeeded;
    if force_ocr || (scanned && !no_ocr) {
        if force_ocr {
            let _ = std::fs::remove_file(&ocr_file);
        }
        if !ocr_file.exists() {
            if let Err(e) = run_ocr(file, &dir) {
                say(&format!("E {e}"));
                ocr = OcrState::Failed(e);
            }
        }
    }
    // text source: the OCR copy when it exists and matches the page count
    let mut text_doc = None;
    if ocr_file.exists() {
        if let Ok(d) = open_doc(&ocr_file) {
            if d.page_count().map(|c| c as usize == n).unwrap_or(false) {
                text_doc = Some(d);
                ocr = OcrState::Done;
            }
        }
    }
    drop(orig);
    let src: &Path = if text_doc.is_some() { &ocr_file } else { file };
    let mut doc = match text_doc {
        Some(d) => d,
        None => open_doc(&file.to_path_buf())?,
    };

    say("S analysing...");
    let mut has_text = Vec::with_capacity(n);
    let mut lines: Vec<Line> = Vec::new();
    let mut hist: BTreeMap<u32, u64> = BTreeMap::new();
    let mut edges: Vec<Vec<Cand>> = Vec::with_capacity(n);
    let (mut sizes, mut targets, mut raw_refs, mut raw_links) = (Vec::with_capacity(n), Vec::new(), Vec::new(), Vec::new());
    let mut chem_col = crate::chem::Collector::default();
    for p in 0..n {
        if p > 0 && p % REOPEN_EVERY == 0 {
            // MuPDF keeps every touched page's objects; reopening bounds the child's peak memory
            if let Ok(d) = open_doc(&src.to_path_buf()) {
                doc = d;
            }
        }
        if p % PROGRESS_EVERY == 0 {
            say(&format!("P {p} {n}"));
        }
        match analyze_page(&doc, p, want || chem.is_some()) {
            Some(info) => {
                sizes.push(info.size);
                if let Some(pin) = &info.pin {
                    if want {
                        let (t, r) = previews::extract_page(pin);
                        targets.extend(t);
                        raw_refs.extend(r);
                    }
                    crate::chem::extract_page(pin, &mut chem_col);
                }
                raw_links.extend(info.links);
                has_text.push(info.chars >= TEXT_MIN_CHARS);
                edges.push(info.edge);
                lines.extend(info.short);
                for (k, c) in info.hist {
                    *hist.entry(k).or_default() += c;
                }
            }
            None => {
                has_text.push(false);
                edges.push(Vec::new());
                sizes.push((612.0, 792.0));
            }
        }
    }
    let page_map = pages::detect(&edges);
    let (index, index_source, skip) = build_index(&lines, n, heading::body_size(&hist), &page_map);
    let mut pinfo = cache::PreviewInfo::default();
    if want {
        say("S previews...");
        // the book's own outline is a better source of section targets than our generated index
        let mut real = outline_entries(file);
        toc::refine_y(&mut real, &lines, n);
        let built = pstore::build(targets, raw_refs, raw_links, if real.is_empty() { &index } else { &real }, &sizes, &skip);
        pstore::write(&dir, &built, n).map_err(|e| e.to_string())?;
        pinfo = cache::PreviewInfo { done: true, targets: built.targets.len() as u32, refs: built.refs.len() as u32 };
    }
    let mut cinfo = cache::ChemInfo::default();
    if let Some(t) = &chem {
        say("S chemical names...");
        cinfo = chem_pass(chem_col, t, &dir, n);
    }
    let a = Analysis { version: cache::VERSION, pages: n as u32, has_text, scanned, ocr, index, index_source, page_map, previews: pinfo, extras: Default::default(), chem: cinfo };
    cache::save(&dir, &a).map_err(|e| e.to_string())
}

/// Resolve the collected candidates and write `chem.bin`. Failures (no java, OPSIN hanging, ...) leave the
/// feature without results for this document and never fail the analysis.
fn chem_pass(col: crate::chem::Collector, t: &crate::chem::Tools, dir: &Path, pages: usize) -> cache::ChemInfo {
    use crate::chem;
    let candidates = col.unique() as u32;
    if std::env::var_os("STRATA_DEBUG").is_some() {
        eprintln!("chem: {candidates} distinct candidates, {} occurrences", col.occs.len());
    }
    let fail = |e: String| cache::ChemInfo { version: chem::VERSION, candidates, error: e, ..Default::default() };
    let _ = std::fs::remove_file(chem::bin_path(dir));
    match chem::resolve(col, t, &dir.join("chem.tmp")) {
        Ok(b) => match chem::write(dir, &b, pages) {
            Ok(()) => cache::ChemInfo { version: chem::VERSION, candidates, accepted: b.accepted, names: b.names.len() as u32, occs: b.occs.len() as u32, error: String::new() },
            Err(e) => fail(e.to_string()),
        },
        Err(e) => fail(e),
    }
}

/// `strata --dump-chem <file> [first] [last]`: developer aid. Every name found on those pages (1-based)
/// with its rectangle and SMILES, read from the cache.
pub fn dump_chem(args: &[String]) -> ExitCode {
    let Some(f) = args.first().map(PathBuf::from) else { return ExitCode::from(2) };
    let Ok(dir) = cache::dir_for(&f) else { return ExitCode::FAILURE };
    let Some(store) = crate::chem::Store::open(&dir) else {
        let why = cache::load(&dir).map(|a| a.chem.error).filter(|e| !e.is_empty()).unwrap_or_else(|| "run strata --analyze FILE --chem first".into());
        eprintln!("no chemical names in the cache ({why})");
        return ExitCode::FAILURE;
    };
    let a: u32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1).max(1);
    let b: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(u32::MAX);
    eprintln!("{} names, {} occurrences", store.name_count(), store.occ_count());
    for (p, o) in store.all_occs() {
        if p + 1 < a || p + 1 > b {
            continue;
        }
        let Some(e) = store.entry(o.name) else { continue };
        println!("p{:<4} [{:6.1} {:6.1} {:6.1} {:6.1}] {:<32} {}  {} {}", p + 1, o.rect[0], o.rect[1], o.rect[2], o.rect[3], e.name, e.smiles, e.formula, e.mass);
    }
    ExitCode::SUCCESS
}

/// The PDF's own outline, flattened.
fn outline_entries(file: &Path) -> Vec<IndexEntry> {
    fn walk(list: &[mupdf::Outline], level: u8, out: &mut Vec<IndexEntry>) {
        for o in list {
            if let Some(d) = o.dest {
                let y = match d.kind {
                    mupdf::DestinationKind::XYZ { top, .. } | mupdf::DestinationKind::FitH { top } | mupdf::DestinationKind::FitBH { top } => top.unwrap_or(0.0),
                    mupdf::DestinationKind::FitR { top, .. } => top,
                    _ => 0.0,
                };
                out.push(IndexEntry { title: o.title.clone(), page: d.loc.page_number, y, level });
            }
            walk(&o.down, level.saturating_add(1), out);
        }
    }
    let mut out = Vec::new();
    if let Ok(doc) = open_doc(&file.to_path_buf()) {
        if let Ok(o) = doc.outlines() {
            walk(&o, 1, &mut out);
        }
    }
    out
}

/// The book's own contents when it has one that resolves, else heading heuristics.
fn build_index(lines: &[Line], n: usize, body: f32, map: &pages::PageMap) -> (Vec<IndexEntry>, IndexSource, Vec<bool>) {
    let det = toc::detect(lines, n);
    let mut skip = heading::index_pages(lines, n);
    for &p in &det.pages {
        skip[p as usize] = true;
    }
    let debug = std::env::var_os("STRATA_DEBUG").is_some();
    if debug {
        eprintln!("contents pages {:?}, {} raw entries", det.pages, det.raw.len());
    }
    if det.raw.len() >= 5 {
        let r = toc::resolve(&det, lines, n, map);
        if debug {
            eprintln!("resolved {} located {}", r.entries.len(), r.located);
        }
        // a ToC whose titles mostly cannot be found on their pages points at a wrong offset
        if r.entries.len() >= 5 && r.located * 5 >= r.entries.len() {
            return (r.entries, IndexSource::Contents, skip);
        }
    }
    let start = det.pages.first().copied();
    let index = heading::build_index(lines, body, n, &skip, start);
    (index, IndexSource::Heuristic, skip)
}

/// `strata --dump-lines <file> [first] [last]`: developer aid showing the heading metrics.
pub fn dump_lines(args: &[String]) -> ExitCode {
    let Some(f) = args.first() else { return ExitCode::from(2) };
    let Ok(doc) = open_doc(&PathBuf::from(f)) else { return ExitCode::FAILURE };
    let n = doc.page_count().unwrap_or(0) as usize;
    let a: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let b: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(a).min(n.saturating_sub(1));
    eprintln!("outline entries: {} pages: {n}", doc.outlines().map_or(0, |o| o.len()));
    for p in a..=b {
        if let Some(i) = analyze_page(&doc, p, false) {
            for l in i.short {
                println!("{p:4} size {:5.1} b{} gap {:6.1}/{:6.1} y {:6.1} | {}", l.size, l.bold as u8, l.gap_above, l.gap_below, l.y0, l.text);
            }
        }
    }
    ExitCode::SUCCESS
}

/// `strata --write-index <src> <dst>`: copy of the PDF with the generated outline.
pub fn write_index(args: &[String]) -> ExitCode {
    let (Some(src), Some(dst)) = (args.first(), args.get(1)) else {
        eprintln!("usage: strata --write-index <src> <dst>");
        return ExitCode::from(2);
    };
    match write_index_inner(Path::new(src), dst) {
        Ok(()) => {
            say("D");
            ExitCode::SUCCESS
        }
        Err(e) => {
            say(&format!("E {e}"));
            ExitCode::FAILURE
        }
    }
}

fn write_index_inner(src: &Path, dst: &str) -> Result<(), String> {
    let dir = cache::dir_for(src).map_err(|e| e.to_string())?;
    let a = cache::load(&dir).ok_or("no generated index (run :reindex first)")?;
    if a.index.is_empty() {
        return Err("generated index is empty".into());
    }
    let mut pdf = mupdf::pdf::PdfDocument::open(src).map_err(|_| "not a PDF".to_string())?;
    let origins: Vec<f32> = (0..a.pages as i32)
        .map(|p| pdf.load_page(p).and_then(|pg| pg.bounds()).map(|b| b.y0).unwrap_or(0.0))
        .collect();
    let toc = outline_tree(&a.index, &origins);
    pdf.set_outlines(&toc).map_err(|e| e.to_string())?;
    pdf.save(dst).map_err(|e| e.to_string())
}

/// Nest a flat, level-annotated list into outline items.
pub fn outline_tree(entries: &[IndexEntry], origins: &[f32]) -> Vec<mupdf::Outline> {
    use mupdf::document::Location;
    use mupdf::link::LinkDestination;
    fn build(entries: &[IndexEntry], i: &mut usize, level: u8, origins: &[f32]) -> Vec<mupdf::Outline> {
        let mut out = Vec::new();
        while *i < entries.len() && entries[*i].level >= level {
            let e = &entries[*i];
            *i += 1;
            let top = e.y + origins.get(e.page as usize).copied().unwrap_or(0.0);
            let down = build(entries, i, e.level + 1, origins);
            out.push(mupdf::Outline {
                title: e.title.clone(),
                uri: None,
                dest: Some(LinkDestination {
                    loc: Location { chapter: 0, page_in_chapter: e.page, page_number: e.page },
                    kind: mupdf::DestinationKind::XYZ { left: None, top: Some(top), zoom: None },
                }),
                down,
            });
        }
        out
    }
    let mut i = 0;
    build(entries, &mut i, 1, origins)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(t: &str, level: u8) -> IndexEntry {
        IndexEntry { title: t.into(), page: 0, y: 0.0, level }
    }

    #[test]
    fn tree_nesting() {
        let t = outline_tree(&[e("a", 1), e("a1", 2), e("a1x", 3), e("a2", 2), e("b", 1)], &[0.0]);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].down.len(), 2);
        assert_eq!(t[0].down[0].down[0].title, "a1x");
        assert!(t[1].down.is_empty());
    }
}

/// `strata --dump-previews <file> [n] [kind]`: developer aid. Counts by kind, then `n` sampled
/// references with the text under them and the target they resolve to.
pub fn dump_previews(args: &[String]) -> ExitCode {
    let Some(f) = args.first().map(PathBuf::from) else { return ExitCode::from(2) };
    let n: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(20);
    let only = args.get(2).cloned();
    let Ok(dir) = cache::dir_for(&f) else { return ExitCode::FAILURE };
    let Some(store) = pstore::Store::open(&dir) else {
        eprintln!("no previews in the cache (run strata --analyze first)");
        return ExitCode::FAILURE;
    };
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for t in &store.targets {
        *counts.entry(t.kind.name().to_string()).or_default() += 1;
    }
    eprintln!("targets {} refs {} : {counts:?}", store.targets.len(), store.ref_count());
    let ocr = cache::ocr_path(&dir);
    let doc = open_doc(&if ocr.exists() { ocr } else { f.clone() }).ok();
    let pages = doc.as_ref().and_then(|d| d.page_count().ok()).unwrap_or(0) as u32;
    let mut all: Vec<(u32, previews::Ref)> = Vec::new();
    for p in 0..pages {
        all.extend(store.refs_on(p).into_iter().map(|r| (p, r)));
    }
    let mut rc: BTreeMap<String, usize> = BTreeMap::new();
    for (_, r) in &all {
        *rc.entry(store.targets[r.target as usize].kind.name().to_string()).or_default() += 1;
    }
    eprintln!("refs by target kind: {rc:?}");
    let mut state = 0x9e3779b97f4a7c15u64;
    let mut picked = 0;
    while picked < n && !all.is_empty() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let (p, r) = all[(state % all.len() as u64) as usize];
        let t = &store.targets[r.target as usize];
        if std::env::var_os("FAR").is_some() && (t.page as i64 - p as i64).abs() <= 60 {
            all.retain(|(pp, rr)| !(*pp == p && rr.target == r.target));
            continue;
        }
        if only.as_ref().is_some_and(|k| k != t.kind.name()) {
            if rc.get(only.as_ref().unwrap()).is_none() {
                break;
            }
            continue;
        }
        picked += 1;
        let txt = doc.as_ref().map(|d| text_in(d, p, r.rect)).unwrap_or_default();
        let ttxt = doc.as_ref().map(|d| text_in(d, t.page, t.rect)).unwrap_or_default();
        println!("p{:<4} {:<22} -> {} p{} y{:.0}-{:.0}\n       target: {}", p + 1, format!("'{txt}'"), t.title(), t.page + 1, t.rect[1], t.rect[3], &ttxt.chars().take(110).collect::<String>());
    }
    ExitCode::SUCCESS
}

fn text_in(doc: &Document, p: u32, r: [f32; 4]) -> String {
    crate::render::text_in_rect(doc, p, r).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `strata --dump-recall <file> [kind]`: for each kind, distinct labels referenced in the text versus
/// labels found as targets (developer aid for tuning recall).
pub fn dump_recall(args: &[String]) -> ExitCode {
    use std::collections::{BTreeMap, BTreeSet};
    let Some(f) = args.first() else { return ExitCode::from(2) };
    let only = args.get(1).cloned();
    let Ok(doc) = open_doc(&PathBuf::from(f)) else { return ExitCode::FAILURE };
    let n = doc.page_count().unwrap_or(0) as usize;
    let mut refd: BTreeMap<String, BTreeMap<String, u32>> = BTreeMap::new();
    let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for p in 0..n {
        let Some(info) = analyze_page(&doc, p, true) else { continue };
        let Some(pin) = info.pin else { continue };
        if std::env::var("STRATA_ROWS").ok().and_then(|v| v.parse::<usize>().ok()) == Some(p + 1) {
            for l in previews::debug_rows(&pin) {
                println!("{l}");
            }
            println!("images {:?}", pin.images);
        }
        let (t, r) = previews::extract_page(&pin);
        for t in t {
            if std::env::var("STRATA_ROWS").ok().and_then(|v| v.parse::<usize>().ok()) == Some(p + 1) {
                println!("TARGET {} {:?}", t.title(), t.rect);
            }
            found.entry(t.kind.name().to_string()).or_default().insert(t.label);
        }
        for r in r {
            refd.entry(r.kind.name().to_string()).or_default().entry(r.label).or_insert(p as u32 + 1);
        }
    }
    for (k, labels) in &refd {
        if only.as_ref().is_some_and(|o| o != k) {
            continue;
        }
        let have = found.get(k);
        let missing: Vec<(&String, &u32)> = labels.iter().filter(|(l, _)| !have.is_some_and(|h| h.contains(*l))).collect();
        println!("{k}: referenced {} distinct labels, {} found as targets, {} missing", labels.len(), labels.len() - missing.len(), missing.len());
        let shown: Vec<String> = missing.iter().take(std::env::var("STRATA_MISSING").ok().and_then(|v| v.parse().ok()).unwrap_or(25)).map(|(l, p)| format!("{l}@p{p}")).collect();
        println!("   missing e.g. {}", shown.join(" "));
    }
    ExitCode::SUCCESS
}
