//! Viewer side of the chemical-name previews: hover rectangles and popups read lazily from `chem.bin`.
//! Nothing here runs unless the document has a `chem.bin` and the option is not `false`.

use super::*;
use crate::chem;
use crate::config::ChemMode;
use crate::render::SvgReq;

/// Hover keys at or above this are chemical names (below: preview references).
pub(super) const CHEM_KEY: usize = 1 << 24;
/// Hint targets at or above this are chemical names (the rest of the bits are the name).
pub(super) const CHEM_ID: u32 = 1 << 31;

impl App {
    /// The programs the analysis child needs, when the option wants the feature. A hard `true` says
    /// what is missing; `auto` stays silent.
    pub(super) fn chem_tools(&mut self) -> Option<chem::Tools> {
        if self.cfg.chem_names == ChemMode::Off {
            return None;
        }
        match chem::find_tools(&self.cfg.opsin_jar) {
            Ok(t) => Some(t),
            Err(e) => {
                if self.cfg.chem_names == ChemMode::On {
                    self.err(format!("chem-names: {e}"));
                }
                None
            }
        }
    }

    pub(super) fn load_chem(&mut self, dir: &std::path::Path, a: &Analysis) {
        self.chem_refs.clear();
        self.chem = if self.cfg.chem_names != ChemMode::Off && a.chem.version == chem::VERSION && a.chem.names > 0 { chem::Store::open(dir) } else { None };
    }

    fn chem_refs_for(&mut self, page: u32) -> &Vec<chem::Occ> {
        if self.chem_refs.len() > 40 {
            self.chem_refs.clear();
        }
        let st = &self.chem;
        self.chem_refs.entry(page).or_insert_with(|| st.as_ref().map(|s| s.occs_on(page)).unwrap_or_default())
    }

    /// The chemical name under the mouse: (page, key, name).
    pub(super) fn chem_at(&mut self) -> Option<(u32, usize, u32)> {
        self.chem.as_ref()?;
        let s = self.scale();
        let (mx, my) = (self.cursor.0 as f32, self.cursor.1 as f32);
        if my >= self.doc_h() as f32 || mx < 0.0 || my < 0.0 {
            return None;
        }
        let (xp, yp) = (self.x0() + mx / s, self.sy + my / s);
        let (p, lx, ly) = self.page_point(xp, yp);
        let page = p as u32;
        self.chem_refs_for(page).iter().enumerate().find(|(_, r)| lx >= r.rect[0] - 1.0 && lx <= r.rect[2] + 1.0 && ly >= r.rect[1] - 1.0 && ly <= r.rect[3] + 1.0).map(|(i, r)| (page, CHEM_KEY + i, r.name))
    }

    /// Chemical names on screen that no preview reference covers, for `p` hints.
    pub(super) fn chem_hints(&mut self, pages: &[usize], doc_h: f32) -> Vec<(u32, [f32; 4], u32)> {
        let s = self.scale();
        let mut out = Vec::new();
        for &p in pages {
            let (_, py) = self.page_origin(p);
            let covered: Vec<[f32; 4]> = self.refs_for(p as u32).iter().map(|r| r.rect).collect();
            for o in self.chem_refs_for(p as u32).clone() {
                let (y0, y1) = (py as f32 + o.rect[1] * s, py as f32 + o.rect[3] * s);
                let hit = covered.iter().any(|c| o.rect[0] < c[2] && c[0] < o.rect[2] && o.rect[1] < c[3] && c[1] < o.rect[3]);
                if y1 > 0.0 && y0 < doc_h && !hit {
                    out.push((p as u32, o.rect, CHEM_ID | o.name));
                }
            }
        }
        out
    }

    pub(super) fn hover_chem(&mut self, page: u32, key: usize) {
        let Some((name, rect)) = self.chem_refs_for(page).get(key - CHEM_KEY).map(|o| (o.name, o.rect)) else { return };
        self.open_chem_popup(name, Some((page, rect)), true);
    }

    pub(super) fn open_chem_popup(&mut self, name: u32, from: Option<(u32, [f32; 4])>, hover: bool) {
        let Some(e) = self.chem.as_ref().and_then(|c| c.entry(name)) else { return };
        let s = self.scale();
        let ref_rect = from.map(|(pg, r)| {
            let (ox, oy) = self.page_origin(pg as usize);
            ((ox as f32 + r[0] * s) as i32, (oy as f32 + r[1] * s) as i32, (ox as f32 + r[2] * s) as i32, (oy as f32 + r[3] * s) as i32)
        });
        let anchor = (self.cursor.0 as i32, self.cursor.1 as i32);
        let info = format!("{}   {} g/mol", e.formula, e.mass);
        self.popup = Some(Popup { target: CHEM_ID | name, id: 0, tile: None, zoom: 1.0, scroll: 0, hover, anchor, ref_rect, title: e.name, note: None, smiles: Some(e.smiles), info: Some(info), rect: (0, 0, 0, 0) });
        if !hover {
            self.mode = Mode::Popup;
        }
        self.request_chem_popup();
    }

    /// (Re)render the open chem popup: the SVG is read from the cache now and dropped after the render.
    pub(super) fn request_chem_popup(&mut self) {
        let Some(p) = self.popup.as_mut().filter(|p| p.smiles.is_some()) else { return };
        let Some(svg) = self.chem.as_ref().and_then(|c| c.svg(p.target & !CHEM_ID)) else { return };
        let px = (230.0 * self.dpi * p.zoom).min(1400.0);
        self.popup_seq += 1;
        p.id = self.popup_seq;
        let recolor = self.applied.recolor.with_enabled(self.cfg.recolor.enabled);
        let _ = self.render.req_tx.send(Cmd::Svg(SvgReq { id: p.id, svg, px, recolor }));
    }

    pub(super) fn open_chem_list(&mut self) {
        let Some(st) = &self.chem else { return self.err(self.chem_why()) };
        let map = self.analysis.as_ref().map(|a| &a.page_map);
        // one row per name: its first page and how often it occurs
        let mut rows: HashMap<u32, (u32, f32, u32)> = HashMap::new();
        for (page, o) in st.all_occs() {
            let r = rows.entry(o.name).or_insert((page, o.rect[1], 0));
            r.2 += 1;
        }
        let mut names: Vec<(u32, (u32, f32, u32))> = rows.into_iter().collect();
        names.sort_by_key(|(n, (p, _, _))| (*p, *n));
        let items: Vec<PickItem> = names
            .into_iter()
            .filter_map(|(n, (page, y, count))| {
                let e = st.entry(n)?;
                Some(PickItem {
                    label: e.name,
                    detail: format!("{}  {} g/mol", e.formula, e.mass),
                    right: format!("p.{}{}", pages::label(map, page), if count > 1 { format!("  x{count}") } else { String::new() }),
                    act: Act::Goto(page, y),
                    group: Group::Plain,
                    bonus: 0,
                })
            })
            .collect();
        self.overlay = Overlay::Pick(Pick::new(PickKind::Chem, "Chemical names", items));
    }

    /// Why there are no chemical names to show.
    fn chem_why(&self) -> String {
        if self.cfg.chem_names == ChemMode::Off {
            return "chem-names is off".into();
        }
        if let Err(e) = chem::find_tools(&self.cfg.opsin_jar) {
            return format!("Chemical names unavailable: {e}");
        }
        match self.analysis.as_ref().map(|a| &a.chem) {
            Some(c) if c.version == chem::VERSION && !c.error.is_empty() => format!("Chemical names: {}", c.error),
            Some(c) if c.version == chem::VERSION => "No chemical names found in this document".into(),
            _ => "Chemical names: analysis pending".into(),
        }
    }
}
