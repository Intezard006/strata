//! Chemical names -> structure previews.
//!
//! Everything heavy happens in the analysis child (`strata --analyze FILE --chem`): candidate names
//! are spotted in the page text by cheap morphology, OPSIN (a JVM, one batch call) turns the unique
//! ones into SMILES, Open Babel (one batch call) draws them as SVG and computes formula and mass.
//! The result is one file, `chem.bin`, which the viewer reads lazily (an occurrence list per page and,
//! per hover, one name entry plus its SVG). Nothing here runs unless the feature is on.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use crate::previews::PageIn;

/// Bump when the candidate rules or the file layout change.
pub const VERSION: u32 = 1;
const MAGIC: &[u8; 4] = b"SCH1";
/// Unique candidate strings sent to OPSIN per document.
pub const MAX_FORMS: usize = 20_000;
const MAX_OCCS: usize = 300_000;
/// Molecules bigger than this are not drawn.
pub const MAX_HEAVY: usize = 150;
/// Largest SVG kept per structure.
pub const MAX_SVG: usize = 48 * 1024;
pub const TOOL_TIMEOUT: Duration = Duration::from_secs(120);
const OCC_REC: usize = 20;
const IDX_REC: usize = 16;

// ---- text rules -------------------------------------------------------------------------------

const SUFFIXES: &[&str] = &[
    "ane", "ene", "yne", "ol", "one", "al", "oic", "amine", "amide", "imide", "ide", "ate", "ite", "yl", "ole", "ine", "ile", "ium", "phene", "pyran", "furan", "ridine",
    "azole", "oxide", "anol", "amidine", "imine", "azine", "phosphine", "phosphole", "phosphane", "borane", "silane", "arene", "hyde", "ether", "ester",
    "anone", "enone", "amic", "azide", "iodide", "ylene", "thiol", "olane", "idine",
];

/// Names that have no systematic suffix.
const TRIVIAL: &[&str] = &[
    "water", "ammonia", "ammonium", "phosphonium", "urea", "thiourea", "glucose", "fructose", "sucrose", "lactose", "maltose", "galactose", "ribose", "chloroform", "bromoform", "iodoform",
    "benzaldehyde", "formaldehyde", "acetaldehyde", "phosgene", "styrene", "adenine", "guanine", "cytosine", "thymine", "uracil", "caffeine", "nicotine",
];

/// English words (and chemical-sounding non-molecules) that pass the morphology but must never be offered.
const STOP: &[&str] = &[
    "bipyramidal", "tetracarbene", "carbinol", "vinylene", "methyl ketone", "ethyl carbenium", "methylketone", "phenylene",
    "determine", "determined", "examine", "examined", "combine", "combined", "imagine", "machine", "routine", "discipline", "medicine", "genuine", "doctrine", "pristine",
    "divine", "feline", "canine", "baseline", "timeline", "outline", "guideline", "pipeline", "streamline", "headline", "deadline", "underline", "borderline", "online",
    "offline", "decline", "incline", "recline", "define", "defined", "refine", "refined", "alkaline", "undefined", "engine", "magazine", "intestine", "adrenaline",
    "state", "states", "stated", "create", "created", "relate", "related", "indicate", "indicated", "separate", "separated", "generate", "generated", "demonstrate",
    "estimate", "estimated", "operate", "ultimate", "moderate", "immediate", "intermediate", "substrate", "template", "candidate", "climate", "approximate",
    "appropriate", "alternate", "activate", "activated", "evaluate", "calculate", "calculated", "correlate", "accurate", "adequate", "aggregate", "associate",
    "associated", "cooperate", "duplicate", "elaborate", "initiate", "investigate", "isolate", "isolated", "regulate", "stimulate", "terminate", "translate",
    "coordinate", "participate", "anticipate", "complicate", "complicated", "dominate", "eliminate", "eliminated", "formulate", "illustrate", "illustrated", "mediate",
    "migrate", "motivate", "nominate", "orientate", "penetrate", "populate", "negotiate", "radiate", "saturate", "saturated", "simulate", "speculate", "substitute",
    "tabulate", "titrate", "validate", "vibrate", "hesitate", "fluctuate", "accommodate", "concentrate", "concentrated", "correspondate", "private", "climate",
    "side", "sides", "guide", "provide", "provided", "decide", "decided", "divide", "divided", "inside", "outside", "beside", "preside", "reside", "collide", "coincide",
    "alone", "phone", "someone", "anyone", "everyone", "bone", "stone", "tone", "zone", "throne", "ozone", "cyclone", "undone", "milestone", "backbone", "cornerstone",
    "control", "controls", "controlled", "protocol", "symbol", "general", "generally", "signal", "signals", "final", "finally", "original", "additional", "total", "typical",
    "typically", "special", "specially", "natural", "naturally", "central", "neutral", "formal", "normal", "internal", "external", "optional", "potential", "essential",
    "partial", "partially", "spectral", "several", "natural", "interval", "arrival", "survival", "approval", "removal", "proposal", "refusal", "reversal", "renewal",
    "denial", "dismissal", "betrayal", "portrayal", "disposal", "appraisal", "retrieval", "withdrawal", "universal", "personal", "regional", "national", "rational",
    "emotional", "conventional", "functional", "directional", "orbital", "orbitals", "digital", "capital", "hospital", "animal", "mineral", "crystal", "crystals",
    "metal", "metals", "metallic", "material", "materials", "chemical", "chemicals", "physical", "physically", "biological", "theoretical", "analytical", "empirical",
    "practical", "critical", "typical", "optical", "vertical", "vertical", "tropical", "logical", "technical", "mechanical", "electrical", "numerical", "statistical",
    "whole", "role", "console", "capsule", "schedule", "module", "molecule", "molecules", "particle", "article", "vehicle", "example", "examples", "sample", "samples",
    "simple", "simply", "single", "triple", "double", "multiple", "people", "principle", "principles", "available", "possible", "reasonable", "considerable", "variable",
    "stable", "unstable", "suitable", "notable", "table", "tables", "cable", "visible", "responsible", "sensible", "flexible", "compatible", "reversible", "irreversible",
    "scene", "gene", "genes", "serene", "obscene", "marine", "routine", "plane", "crane", "mundane", "humane", "arcane", "insane", "profane", "membrane", "membranes",
    "site", "sites", "write", "white", "quite", "invite", "favorite", "favourite", "opposite", "composite", "requisite", "exquisite", "satellite", "granite", "finite",
    "infinite", "definite", "indefinite", "elite", "suite", "excite", "ignite", "unite", "polite", "recite", "despite", "website", "campsite", "parasite", "dolomite",
    "ether", "ethers", "ester", "esters", "after", "water-soluble", "other", "either", "neither", "together", "whether", "further", "rather", "another", "whatever",
    "yield", "yields", "ethyl-", "number", "numbers", "carbon-", "positive", "negative", "relative", "relatively", "active", "inactive", "reactive", "reactivity",
    "alcohol", "alcohols", "amine", "amines", "amide", "amides", "ketone", "ketones", "alkane", "alkanes", "alkene", "alkenes", "alkyne", "alkynes", "arene", "arenes",
    "aldehyde", "aldehydes", "halide", "halides", "oxide", "oxides", "sulfide", "sulfides", "hydride", "hydrides", "nitrile", "nitriles", "imine", "imines", "phenol",
    "phenols", "thiol", "thiols", "ligand", "ligands", "carbene", "carbenes", "carbanion", "carbocation", "carbonyl", "carboxyl", "hydroxyl", "amino", "nitro",
    "alkyl", "alkyls", "aryl", "aryls", "acyl", "vinyl", "allyl", "benzyl", "phenyl", "methyl", "ethyl", "propyl", "butyl", "pentyl", "hexyl", "radical", "radicals",
    "anion", "anions", "cation", "cations", "isomer", "isomers", "enantiomer", "enantiomers", "diastereomer", "diastereomers", "monomer", "monomers", "polymer",
    "polymers", "aromatic", "aliphatic", "heterocycle", "heterocycles", "substituent", "substituents", "nucleophile", "electrophile", "nucleophiles", "electrophiles",
    "catalyst", "catalysts", "reagent", "reagents", "solvent", "solvents", "carbocycle", "carbonate", "hydrocarbon", "hydrocarbons", "oxidation", "reduction",
    "ketene", "dienes", "diene", "triene", "olefin", "olefins", "enolate", "enolates", "enamine", "enamines", "ylide", "ylides", "azide", "azides", "borate",
    "silicate", "phosphate", "phosphates", "sulfate", "sulfates", "nitrate", "nitrates", "nitrite", "carboxylate", "acetate", "acetates",
];

const SECOND: &[&str] = &[
    "acid", "oxide", "chloride", "bromide", "iodide", "fluoride", "hydroxide", "ether", "ester", "anhydride", "sulfide", "sulfate", "sulphate", "nitrate", "cyanide",
    "azide", "peroxide", "hydride", "carbonate", "acetate", "benzoate", "sulfoxide", "sulfone", "ketone", "alcohol", "amine", "glycol", "carboxylate", "formate",
    "phosphate", "nitrite", "sulfite", "bicarbonate", "acetonitrile",
];

/// Common abbreviations accepted verbatim (all other all-caps tokens are dropped): (token, SMILES).
const ABBREV: &[(&str, &str)] = &[
    ("THF", "C1CCOC1"),
    ("DMF", "CN(C)C=O"),
    ("DMSO", "CS(C)=O"),
    ("DCM", "ClCCl"),
    ("MeCN", "CC#N"),
    ("Et2O", "CCOCC"),
    ("MeOH", "CO"),
    ("EtOH", "CCO"),
    ("AcOH", "CC(=O)O"),
    ("EtOAc", "CCOC(C)=O"),
    ("TFA", "OC(=O)C(F)(F)F"),
    ("DME", "COCCOC"),
    ("NMP", "CN1CCCC1=O"),
    ("HMPA", "CN(C)P(=O)(N(C)C)N(C)C"),
    ("DIPEA", "CCN(C(C)C)C(C)C"),
    ("Et3N", "CCN(CC)CC"),
    ("DBU", "C1CCC2=NCCCN2CC1"),
    ("DABCO", "C1CN2CCN1CC2"),
    ("DMAP", "CN(C)c1ccncc1"),
    ("PPh3", "c1ccc(cc1)P(c1ccccc1)c1ccccc1"),
    ("Ph3P", "c1ccc(cc1)P(c1ccccc1)c1ccccc1"),
    ("NBS", "O=C1CCC(=O)N1Br"),
    ("NCS", "O=C1CCC(=O)N1Cl"),
    ("TMEDA", "CN(C)CCN(C)C"),
    ("DMA", "CC(=O)N(C)C"),
    ("CHCl3", "ClC(Cl)Cl"),
];

/// Element names rendered as a single atom: (name, symbol, standard atomic weight).
const ELEMENTS: &[(&str, &str, f32)] = &[
    ("hydrogen", "H", 1.008),
    ("helium", "He", 4.0026),
    ("lithium", "Li", 6.94),
    ("beryllium", "Be", 9.0122),
    ("boron", "B", 10.81),
    ("carbon", "C", 12.011),
    ("nitrogen", "N", 14.007),
    ("oxygen", "O", 15.999),
    ("fluorine", "F", 18.998),
    ("neon", "Ne", 20.180),
    ("sodium", "Na", 22.990),
    ("magnesium", "Mg", 24.305),
    ("aluminium", "Al", 26.982),
    ("aluminum", "Al", 26.982),
    ("silicon", "Si", 28.085),
    ("phosphorus", "P", 30.974),
    ("sulfur", "S", 32.06),
    ("sulphur", "S", 32.06),
    ("chlorine", "Cl", 35.45),
    ("argon", "Ar", 39.948),
    ("potassium", "K", 39.098),
    ("calcium", "Ca", 40.078),
    ("titanium", "Ti", 47.867),
    ("vanadium", "V", 50.942),
    ("chromium", "Cr", 51.996),
    ("manganese", "Mn", 54.938),
    ("cobalt", "Co", 58.933),
    ("copper", "Cu", 63.546),
    ("zinc", "Zn", 65.38),
    ("gallium", "Ga", 69.723),
    ("germanium", "Ge", 72.630),
    ("arsenic", "As", 74.922),
    ("selenium", "Se", 78.971),
    ("bromine", "Br", 79.904),
    ("krypton", "Kr", 83.798),
    ("ruthenium", "Ru", 101.07),
    ("rhodium", "Rh", 102.91),
    ("palladium", "Pd", 106.42),
    ("cadmium", "Cd", 112.41),
    ("antimony", "Sb", 121.76),
    ("tellurium", "Te", 127.60),
    ("iodine", "I", 126.90),
    ("xenon", "Xe", 131.29),
    ("platinum", "Pt", 195.08),
    ("bismuth", "Bi", 208.98),
];

fn element(lower: &str) -> Option<(&'static str, f32)> {
    ELEMENTS.iter().find(|e| e.0 == lower).map(|e| (e.1, e.2))
}

fn is_stop(lower: &str) -> bool {
    STOP.contains(&lower)
}

/// Strip quotes, trailing punctuation, unbalanced brackets and a possessive. Returns the core and
/// whether trailing punctuation ended the token (a name cannot continue into the next word then).
pub fn strip_edges(w: &str) -> (String, bool) {
    let mut s: &str = w.trim_matches(|c| matches!(c, '"' | '\u{201c}' | '\u{201d}' | '\u{2018}' | '\u{2019}' | '*' | '\u{2020}'));
    let mut brk = false;
    loop {
        let before = s.len();
        let t = s.trim_end_matches(|c| matches!(c, '.' | ',' | ';' | ':' | '!' | '?'));
        if t.len() != s.len() {
            brk = true;
            s = t;
        }
        for sfx in ["'s", "\u{2019}s"] {
            if let Some(t) = s.strip_suffix(sfx) {
                s = t;
            }
        }
        let cnt = |s: &str, c: char| s.chars().filter(|&x| x == c).count();
        if s.ends_with(')') && cnt(s, '(') < cnt(s, ')') {
            s = &s[..s.len() - 1];
            brk = true;
        }
        if s.ends_with(']') && cnt(s, '[') < cnt(s, ']') {
            s = &s[..s.len() - 1];
            brk = true;
        }
        if s.starts_with('(') && cnt(s, '(') > cnt(s, ')') {
            s = &s[1..];
        }
        if s.starts_with('[') && cnt(s, '[') > cnt(s, ']') {
            s = &s[1..];
        }
        // "(pyrrole)": the parentheses wrap the whole token
        if s.len() > 2 && s.starts_with('(') && s.ends_with(')') && wraps(s) {
            s = &s[1..s.len() - 1];
        }
        if s.len() == before {
            break;
        }
    }
    (s.to_string(), brk)
}

/// The first '(' matches the last ')'.
fn wraps(s: &str) -> bool {
    let mut d = 0i32;
    for (i, c) in s.char_indices() {
        match c {
            '(' => d += 1,
            ')' => {
                d -= 1;
                if d == 0 {
                    return i == s.len() - 1;
                }
            }
            _ => {}
        }
    }
    false
}

fn balanced(s: &str) -> bool {
    let (mut p, mut b) = (0i32, 0i32);
    for c in s.chars() {
        match c {
            '(' => p += 1,
            ')' => p -= 1,
            '[' => b += 1,
            ']' => b -= 1,
            _ => {}
        }
        if p < 0 || b < 0 {
            return false;
        }
    }
    p == 0 && b == 0
}

/// Uppercase letters are only legal in names as stereo/locant descriptors (`(R)`, `N-`, `1H-`) or as
/// the capital of a sentence-initial word.
fn case_ok(s: &str) -> bool {
    let cs: Vec<char> = s.chars().collect();
    // spans of parentheses without lowercase letters: descriptors such as (2R,3S)
    let mut desc = vec![false; cs.len()];
    let mut i = 0;
    while i < cs.len() {
        if cs[i] == '(' {
            if let Some(j) = cs[i..].iter().position(|&c| c == ')').map(|j| i + j) {
                if cs[i + 1..j].iter().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || matches!(c, ',' | '\'' | '+' | '-' | ' ')) && j > i + 1 {
                    for d in &mut desc[i..=j] {
                        *d = true;
                    }
                    i = j;
                }
            }
        }
        i += 1;
    }
    for (i, &c) in cs.iter().enumerate() {
        if !c.is_ascii_uppercase() || desc[i] {
            continue;
        }
        let prev_ok = i == 0 || matches!(cs[i - 1], '-' | ',' | '(' | '[') || cs[i - 1].is_ascii_digit();
        let next_sep = cs.get(i + 1).is_some_and(|n| matches!(n, '-' | ','));
        if prev_ok && next_sep {
            continue; // N-, 1H-, N,N-
        }
        if i == 0 && cs[1..].iter().all(|c| !c.is_ascii_uppercase()) {
            continue; // sentence case
        }
        return false;
    }
    true
}

/// Does this single token have the shape of a chemical name? (OPSIN makes the real decision; this
/// only keeps the candidate list small and English out of it.)
pub fn name_like(s: &str) -> bool {
    if s.len() < 4 || s.len() > 100 || !s.is_ascii() {
        return false;
    }
    if !s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ',' | '-' | '(' | ')' | '[' | ']' | '\'' | '+')) {
        return false;
    }
    if s.ends_with('-') || s.starts_with('-') || !balanced(s) {
        return false;
    }
    let letters = s.chars().filter(|c| c.is_ascii_alphabetic()).count();
    if letters < 4 || !case_ok(s) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("poly") || lower.starts_with("oligo") || lower.starts_with("co-poly") {
        return false;
    }
    if is_stop(&lower) {
        return false;
    }
    for bad in ["-fold", "-membered", "-dimensional", "-electron", "-center", "-centre", "-bond", "-like", "-type", "-based", "-catalyzed", "-catalysed", "-mediated", "-promoted", "-derived", "-substituted", "-coordinate", "-ray", "-day", "-year", "-term", "-line", "-state", "-site"] {
        if lower.ends_with(bad) {
            return false;
        }
    }
    let has_digit = s.chars().any(|c| c.is_ascii_digit());
    if has_digit {
        // locants: "pent-2-ene", "2,4-dimethylphenol"; a bare "H2O" or "sp3" has no separator
        return (s.contains('-') || s.contains(',')) && s.chars().next().is_some_and(|c| c.is_ascii_digit() || c == '(' || c == '[' || c.is_ascii_alphabetic()) && letters >= 5;
    }
    if TRIVIAL.contains(&lower.as_str()) {
        return true;
    }
    let core: String = lower.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    core.len() >= 6 && SUFFIXES.iter().any(|sfx| core.ends_with(sfx))
}

fn lower_first(s: &str) -> String {
    let mut cs = s.chars();
    match cs.next() {
        Some(c) if c.is_ascii_uppercase() && cs.clone().all(|x| !x.is_ascii_uppercase()) => format!("{}{}", c.to_ascii_lowercase(), cs.as_str()),
        _ => s.to_string(),
    }
}

/// A word the span logic may use as a name by itself or as part of a longer name.
struct Tok {
    forms: Vec<String>,
    rects: Vec<[f32; 4]>,
    /// Trailing punctuation: the name cannot continue past this token.
    brk: bool,
    /// Lowercase alphabetic only (usable as a second word).
    plain: bool,
}

fn word_rect(w: &crate::previews::W, l: &crate::previews::PLine) -> [f32; 4] {
    [w.x0, l.y0, w.x1, l.y1]
}

fn tokens(pin: &PageIn) -> Vec<Tok> {
    let mut out = Vec::new();
    let n = pin.lines.len();
    let mut skip_first: HashSet<usize> = HashSet::new();
    for (li, l) in pin.lines.iter().enumerate() {
        let nw = l.words.len();
        for (wi, w) in l.words.iter().enumerate() {
            if wi == 0 && skip_first.contains(&li) {
                continue;
            }
            // a hyphen at the end of a line: the name continues on the next line
            if wi + 1 == nw && w.t.len() > 2 && w.t.ends_with('-') && li + 1 < n {
                if let Some(nx) = pin.lines[li + 1].words.first() {
                    let (a, _) = strip_edges(&w.t);
                    let (b, brk) = strip_edges(&nx.t);
                    if a.ends_with('-') && b.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) {
                        let stem = &a[..a.len() - 1];
                        let mut forms = vec![format!("{stem}{b}"), format!("{a}{b}")];
                        // a locant before the break ("propan-1-" / "ol") keeps its hyphen
                        if stem.ends_with(|c: char| c.is_ascii_digit() || c == ',') || b.starts_with(|c: char| c.is_ascii_digit()) {
                            forms.swap(0, 1);
                        }
                        let forms = forms.into_iter().map(|f| lower_first(&f)).collect();
                        skip_first.insert(li + 1);
                        out.push(Tok { forms, rects: vec![word_rect(w, l), word_rect(nx, &pin.lines[li + 1])], brk, plain: false });
                        continue;
                    }
                }
            }
            let (core, brk) = strip_edges(&w.t);
            if core.is_empty() {
                continue;
            }
            let plain = core.len() >= 2 && core.chars().all(|c| c.is_ascii_lowercase());
            out.push(Tok { forms: vec![lower_first(&core)], rects: vec![word_rect(w, l)], brk, plain });
        }
    }
    out
}

/// What the viewer's hover needs to know about one candidate.
pub struct RawOcc {
    pub page: u32,
    /// Token range on the page (greedy longest-first selection happens after OPSIN).
    pub start: u32,
    pub end: u32,
    pub rects: Vec<[f32; 4]>,
    /// Interned candidate strings, best first.
    pub forms: Vec<u32>,
}

/// Interned candidates of a whole document.
#[derive(Default)]
pub struct Collector {
    map: HashMap<String, u32>,
    pub strs: Vec<String>,
    counts: Vec<u32>,
    pub occs: Vec<RawOcc>,
}

impl Collector {
    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.map.get(s) {
            self.counts[i as usize] += 1;
            return i;
        }
        let i = self.strs.len() as u32;
        self.map.insert(s.to_string(), i);
        self.strs.push(s.to_string());
        self.counts.push(1);
        i
    }

    pub fn unique(&self) -> usize {
        self.strs.len()
    }
}

/// Spans share the line geometry: consecutive pieces on one line merge into one rectangle.
fn merge_rects(toks: &[Tok]) -> Vec<[f32; 4]> {
    let mut out: Vec<[f32; 4]> = Vec::new();
    for r in toks.iter().flat_map(|t| t.rects.iter()) {
        match out.last_mut() {
            Some(l) if (l[1] - r[1]).abs() < 2.0 && (l[3] - r[3]).abs() < 2.0 && r[0] >= l[0] - 1.0 => {
                l[2] = l[2].max(r[2]);
                l[0] = l[0].min(r[0]);
            }
            _ => out.push(*r),
        }
    }
    out
}

fn plural_forms(f: &str, into: &mut Vec<String>) {
    if f.len() >= 7 && f.ends_with('s') && !f.ends_with("ss") && f.ends_with(|c: char| c.is_ascii_lowercase()) {
        into.push(f[..f.len() - 1].to_string());
        if let Some(t) = f.strip_suffix("es") {
            into.push(t.to_string());
        }
    }
}

fn is_local(form: &str) -> bool {
    ABBREV.iter().any(|a| a.0 == form) || element(form).is_some()
}

/// Candidate names of one page, added to `col`.
pub fn extract_page(pin: &PageIn, col: &mut Collector) {
    let toks = tokens(pin);
    let n = toks.len();
    for i in 0..n {
        if col.occs.len() >= MAX_OCCS {
            return;
        }
        let ok = |f: &str| is_local(f) || name_like(f);
        for len in 1..=3usize {
            if i + len > n {
                break;
            }
            if len > 1 {
                // inner tokens must continue the phrase: no punctuation, plain words
                if toks[i + len - 2].brk || !toks[i + len - 1].plain || !toks[i + len - 1].forms[0].is_ascii() {
                    break;
                }
            }
            let last = toks[i + len - 1].forms[0].as_str();
            let mut forms: Vec<String> = Vec::new();
            if len == 1 {
                for f in &toks[i].forms {
                    let mut alts = Vec::new();
                    if !is_local(f) {
                        plural_forms(f, &mut alts);
                    }
                    if ok(f) || alts.iter().any(|a| ok(a)) {
                        forms.push(f.clone());
                        forms.extend(alts);
                    }
                }
            } else {
                if !(SECOND.contains(&last) || (len == 2 && toks[i].forms[0].ends_with("yl") && name_like(last))) {
                    continue;
                }
                // "acetic acid": the first word is an -ic/-ous acid stem
                let head = &toks[i].forms[0];
                let acid = last == "acid" && toks[i].plain && (head.ends_with("ic") || head.ends_with("ous")) && head.len() >= 5;
                let head_ok = acid || toks[i..i + len - 1].iter().all(|t| t.forms.iter().any(|f| is_local(f) || name_like(f) || f.ends_with("yl") || f.ends_with("ic")));
                if !head_ok || toks[i..i + len - 1].iter().any(|t| t.brk) {
                    continue;
                }
                let mut parts = vec![String::new()];
                for t in &toks[i..i + len] {
                    let mut next = Vec::new();
                    for p in &parts {
                        for f in t.forms.iter().take(2) {
                            next.push(if p.is_empty() { f.clone() } else { format!("{p} {f}") });
                        }
                    }
                    parts = next;
                }
                forms = parts.into_iter().filter(|f| !is_stop(f)).collect();
            }
            if forms.is_empty() {
                continue;
            }
            forms.dedup();
            let ids: Vec<u32> = forms.iter().map(|f| col.intern(f)).collect();
            col.occs.push(RawOcc { page: pin.page, start: i as u32, end: (i + len) as u32, rects: merge_rects(&toks[i..i + len]), forms: ids });
        }
    }
}

// ---- tools --------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Tools {
    pub java: PathBuf,
    pub obabel: PathBuf,
    pub jar: PathBuf,
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(name)).find(|c| c.is_file()))
}

fn expand_home(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest)).unwrap_or_else(|| PathBuf::from(p)),
        None => PathBuf::from(p),
    }
}

/// Where the OPSIN jar may live: the option, the data dir, and the user's real data dir.
pub fn jar_candidates(opt: &str) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if !opt.is_empty() {
        v.push(expand_home(opt));
    }
    if let Some(d) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        v.push(d.join("strata/opsin.jar"));
    }
    if let Some(h) = std::env::var_os("HOME") {
        v.push(PathBuf::from(h).join(".local/share/strata/opsin.jar"));
    }
    v
}

/// The three programs the feature needs, or the reason one is missing.
pub fn find_tools(jar_opt: &str) -> Result<Tools, String> {
    let java = which("java").ok_or("java not found (install a JRE)")?;
    let obabel = which("obabel").ok_or("obabel not found (install openbabel)")?;
    let jar = jar_candidates(jar_opt).into_iter().find(|p| p.is_file()).ok_or("OPSIN jar not found (put opsin.jar in ~/.local/share/strata/ or set opsin-jar)")?;
    Ok(Tools { java, obabel, jar })
}

/// Run `cmd` with `input` on stdin, collecting stdout; kill it after `timeout`.
fn run_capture(mut cmd: Command, input: Vec<u8>, timeout: Duration) -> Result<Vec<u8>, String> {
    use std::os::unix::process::CommandExt;
    unsafe {
        // the analysis child died: take the tool with it
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| e.to_string())?;
    let mut si = child.stdin.take().ok_or("no stdin")?;
    let mut so = child.stdout.take().ok_or("no stdout")?;
    std::thread::spawn(move || {
        let _ = si.write_all(&input);
    });
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = so.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    match rx.recv_timeout(timeout) {
        Ok(buf) => {
            let _ = child.wait();
            Ok(buf)
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            Err("timed out".into())
        }
    }
}

/// One OPSIN batch: a name per line in, a SMILES (or an empty line) per line out.
fn run_opsin(t: &Tools, names: &[&str]) -> Result<Vec<Option<String>>, String> {
    let mut cmd = Command::new(&t.java);
    cmd.args(["-Xmx128m", "-Xss1m", "-XX:+UseSerialGC", "-XX:TieredStopAtLevel=1", "-Xshare:auto", "-jar"]).arg(&t.jar).arg("-osmi");
    let out = run_capture(cmd, names.join("\n").into_bytes(), TOOL_TIMEOUT).map_err(|e| format!("opsin: {e}"))?;
    parse_opsin(&String::from_utf8_lossy(&out), names.len())
}

pub fn parse_opsin(out: &str, n: usize) -> Result<Vec<Option<String>>, String> {
    let mut v: Vec<Option<String>> = out.lines().map(|l| l.split_whitespace().next().map(str::to_string)).collect();
    // a trailing newline never adds a row, but OPSIN may omit trailing empty rows
    if v.len() > n {
        return Err(format!("opsin: {} answers for {n} names", v.len()));
    }
    v.resize(n, None);
    Ok(v)
}

/// Heavy atoms of a SMILES string (hydrogens and bond/ring characters do not count).
pub fn heavy_atoms(smi: &str) -> usize {
    let b = smi.as_bytes();
    let (mut i, mut n) = (0, 0);
    while i < b.len() {
        match b[i] {
            b'[' => {
                let end = smi[i..].find(']').map_or(b.len(), |e| i + e);
                let inner = smi[i + 1..end].trim_start_matches(|c: char| c.is_ascii_digit());
                let is_h = inner.starts_with('H') && !inner.chars().nth(1).is_some_and(|c| c.is_ascii_lowercase());
                if !is_h {
                    n += 1;
                }
                i = end;
            }
            b'C' if b.get(i + 1) == Some(&b'l') => {
                n += 1;
                i += 1;
            }
            b'B' if b.get(i + 1) == Some(&b'r') => {
                n += 1;
                i += 1;
            }
            b'B' | b'C' | b'N' | b'O' | b'P' | b'S' | b'F' | b'I' | b'b' | b'c' | b'n' | b'o' | b'p' | b's' => n += 1,
            _ => {}
        }
        i += 1;
    }
    n
}

/// Open Babel's depiction reduced to the molecule: black ink, no frame, no title.
pub fn tidy_svg(raw: &str) -> Option<String> {
    let outer = raw.find("<svg")?;
    let j = outer + 4 + raw[outer + 4..].find("<svg")?;
    let tag_end = j + raw[j..].find('>')?;
    let tag = &raw[j..tag_end];
    let vb = tag.split("viewBox=\"").nth(1)?.split('"').next()?;
    let nums: Vec<f32> = vb.split_whitespace().filter_map(|x| x.parse().ok()).collect();
    if nums.len() != 4 || nums[2] <= 0.0 || nums[3] <= 0.0 {
        return None;
    }
    let body_end = tag_end + 1 + raw[tag_end + 1..].find("</svg>")?;
    let mut body = String::new();
    for line in raw[tag_end + 1..body_end].lines() {
        if line.trim_end().ends_with("></text>") {
            continue;
        }
        body.push_str(line);
        body.push('\n');
    }
    let body = body.replace("rgb(76,76,76)", "#000").replace(" opacity=\"1.0\"", "").replace("<text ", "<text font-family=\"Helvetica\" ").replace("  ", " ");
    Some(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w} {h}\" width=\"{w}\" height=\"{h}\" font-family=\"Helvetica\" stroke=\"#000\" stroke-width=\"2\" stroke-linecap=\"round\">\n{body}</svg>\n",
        w = nums[2],
        h = nums[3]
    ))
}

fn atom_svg(sym: &str) -> String {
    format!("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 80 80\" width=\"80\" height=\"80\" font-family=\"Helvetica\"><text font-family=\"Helvetica\" x=\"40\" y=\"54\" text-anchor=\"middle\" font-size=\"44\" font-weight=\"bold\" fill=\"#000\">{sym}</text></svg>\n")
}

/// Per molecule: (formula, mass, svg), keyed by the index given in the input.
type DepictMap = HashMap<usize, (String, String, String)>;

/// Depict and measure `smiles[i]` for every i. A SMILES string Open Babel cannot read ends its run,
/// so the run restarts after it; such molecules are simply absent from the result.
fn run_obabel(t: &Tools, smiles: &[String], dir: &Path) -> DepictMap {
    let mut res: DepictMap = HashMap::new();
    let _ = std::fs::create_dir_all(dir);
    let mut start = 0;
    let mut round = 0;
    while start < smiles.len() && round < 200 {
        round += 1;
        let input: String = (start..smiles.len()).map(|i| format!("{} {}\n", smiles[i], i)).collect();
        let infile = dir.join("in.smi");
        if std::fs::write(&infile, &input).is_err() {
            break;
        }
        // formula and molar mass
        let mut cmd = Command::new(&t.obabel);
        cmd.arg(&infile).args(["-otxt", "--append", "formula MW"]);
        let mut last_seen: Option<usize> = None;
        let mut facts: HashMap<usize, (String, String)> = HashMap::new();
        if let Ok(out) = run_capture(cmd, Vec::new(), TOOL_TIMEOUT) {
            for l in String::from_utf8_lossy(&out).lines() {
                let p: Vec<&str> = l.split_whitespace().collect();
                if let [i, f, m] = p[..] {
                    if let (Ok(i), Ok(m)) = (i.parse::<usize>(), m.parse::<f64>()) {
                        facts.insert(i, (f.to_string(), format!("{m:.2}")));
                        last_seen = Some(last_seen.map_or(i, |l: usize| l.max(i)));
                    }
                }
            }
        }
        // drawings: one file per molecule, matched by the title (= our index)
        let pat = dir.join(format!("r{round}.svg"));
        let mut cmd = Command::new(&t.obabel);
        cmd.arg(&infile).args(["-osvg", "-xC", "-xb", "none", "-xu", "-m", "-O"]).arg(&pat);
        let _ = run_capture(cmd, Vec::new(), TOOL_TIMEOUT);
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if !(name.starts_with(&format!("r{round}")) && name.ends_with(".svg")) {
                    continue;
                }
                if let Ok(raw) = std::fs::read_to_string(e.path()) {
                    let idx = raw.split("<title>").nth(1).and_then(|s| s.split_whitespace().next()).and_then(|s| s.parse::<usize>().ok());
                    if let (Some(i), Some(svg)) = (idx, tidy_svg(&raw)) {
                        if let Some((f, m)) = facts.get(&i) {
                            res.insert(i, (f.clone(), m.clone(), svg));
                        }
                    }
                }
                let _ = std::fs::remove_file(e.path());
            }
        }
        match last_seen {
            Some(i) if i + 1 < smiles.len() => start = i + 2,
            Some(_) => break,
            None => start += 1,
        }
    }
    let _ = std::fs::remove_dir_all(dir);
    res
}

// ---- resolution ---------------------------------------------------------------------------------

pub struct NameEnt {
    pub name: String,
    pub smiles: String,
    pub formula: String,
    pub mass: String,
    /// Index into `Built::svgs`.
    pub svg: u32,
}

#[derive(Default)]
pub struct Built {
    pub names: Vec<NameEnt>,
    pub svgs: Vec<Vec<u8>>,
    /// (page, rect, name), sorted by page then position.
    pub occs: Vec<(u32, [f32; 4], u32)>,
    pub accepted: u32,
}

/// Turn the collected candidates into names with structures. Errors mean "no results"; the caller
/// records them and carries on.
pub fn resolve(col: Collector, t: &Tools, tmp: &Path) -> Result<Built, String> {
    let mut built = Built::default();
    // 1. which candidate strings go to OPSIN (most frequent first when over the cap)
    let mut order: Vec<u32> = (0..col.strs.len() as u32).filter(|&i| !is_local(&col.strs[i as usize])).collect();
    if order.len() > MAX_FORMS {
        order.sort_by_key(|&i| std::cmp::Reverse(col.counts[i as usize]));
        order.truncate(MAX_FORMS);
    }
    let names: Vec<&str> = order.iter().map(|&i| col.strs[i as usize].as_str()).collect();
    let mut smiles: HashMap<u32, String> = HashMap::new();
    if !names.is_empty() {
        for (k, s) in run_opsin(t, &names)?.into_iter().enumerate() {
            if let Some(s) = s.filter(|s| !s.contains('*') && (1..=MAX_HEAVY).contains(&heavy_atoms(s))) {
                smiles.insert(order[k], s);
            }
        }
    }
    built.accepted = smiles.len() as u32;
    for (i, s) in col.strs.iter().enumerate() {
        if let Some(a) = ABBREV.iter().find(|a| a.0 == s) {
            smiles.insert(i as u32, a.1.to_string());
        } else if let Some((sym, _)) = element(s) {
            smiles.insert(i as u32, format!("[{sym}]"));
        }
    }
    // 2. per page, the longest accepted span wins; shorter ones inside it are dropped
    let mut chosen: Vec<(usize, u32)> = Vec::new(); // (occ index, form)
    let mut i = 0;
    while i < col.occs.len() {
        let page = col.occs[i].page;
        let mut j = i;
        while j < col.occs.len() && col.occs[j].page == page {
            j += 1;
        }
        let mut idx: Vec<usize> = (i..j).collect();
        idx.sort_by_key(|&k| (std::cmp::Reverse(col.occs[k].end - col.occs[k].start), col.occs[k].start));
        let mut taken: HashSet<u32> = HashSet::new();
        for k in idx {
            let o = &col.occs[k];
            let Some(&f) = o.forms.iter().find(|f| smiles.contains_key(f)) else { continue };
            if (o.start..o.end).any(|x| taken.contains(&x)) {
                continue;
            }
            taken.extend(o.start..o.end);
            chosen.push((k, f));
        }
        i = j;
    }
    // 3. structures for the SMILES actually used
    let mut used: Vec<u32> = chosen.iter().map(|c| c.1).collect();
    used.sort_unstable();
    used.dedup();
    let mut uniq: Vec<String> = Vec::new();
    let mut by_smiles: HashMap<String, usize> = HashMap::new();
    for f in &used {
        let s = &smiles[f];
        if element(&col.strs[*f as usize]).is_none() {
            by_smiles.entry(s.clone()).or_insert_with(|| {
                uniq.push(s.clone());
                uniq.len() - 1
            });
        }
    }
    let drawn = if uniq.is_empty() { HashMap::new() } else { run_obabel(t, &uniq, tmp) };
    // 4. name table and occurrences
    let mut svg_of: HashMap<String, u32> = HashMap::new();
    let mut name_of: HashMap<u32, u32> = HashMap::new();
    for &f in &used {
        let nm = &col.strs[f as usize];
        let s = &smiles[&f];
        let (formula, mass, svg) = if let Some((sym, w)) = element(nm) {
            (sym.to_string(), format!("{w:.2}"), atom_svg(sym))
        } else {
            let Some((fo, m, svg)) = by_smiles.get(s).and_then(|k| drawn.get(k)) else { continue };
            (fo.clone(), m.clone(), svg.clone())
        };
        if svg.len() > MAX_SVG {
            continue;
        }
        let sid = *svg_of.entry(s.clone()).or_insert_with(|| {
            built.svgs.push(svg.into_bytes());
            built.svgs.len() as u32 - 1
        });
        name_of.insert(f, built.names.len() as u32);
        built.names.push(NameEnt { name: nm.clone(), smiles: s.clone(), formula, mass, svg: sid });
    }
    for (k, f) in chosen {
        if let Some(&n) = name_of.get(&f) {
            let o = &col.occs[k];
            for r in &o.rects {
                built.occs.push((o.page, *r, n));
            }
        }
    }
    built.occs.sort_by(|a, b| a.0.cmp(&b.0).then(a.1[1].total_cmp(&b.1[1])).then(a.1[0].total_cmp(&b.1[0])));
    Ok(built)
}

// ---- chem.bin -----------------------------------------------------------------------------------

pub fn bin_path(dir: &Path) -> PathBuf {
    dir.join("chem.bin")
}

fn put(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

pub fn write(dir: &Path, b: &Built, pages: usize) -> std::io::Result<()> {
    let mut offs = vec![0u32; pages + 1];
    for (p, ..) in &b.occs {
        if (*p as usize) < pages {
            offs[*p as usize + 1] += 1;
        }
    }
    for i in 0..pages {
        offs[i + 1] += offs[i];
    }
    let occs: Vec<&(u32, [f32; 4], u32)> = b.occs.iter().filter(|o| (o.0 as usize) < pages).collect();
    let fixed = 24 + 4 * offs.len() + OCC_REC * occs.len() + IDX_REC * b.names.len();
    // blobs: SVGs first, then name metadata
    let mut svg_off = Vec::with_capacity(b.svgs.len());
    let mut pos = fixed as u32;
    for s in &b.svgs {
        svg_off.push(pos);
        pos += s.len() as u32;
    }
    let metas: Vec<Vec<u8>> = b.names.iter().map(|n| format!("{}\0{}\0{}\0{}", n.name, n.smiles, n.formula, n.mass).into_bytes()).collect();
    let mut buf = Vec::with_capacity(pos as usize + metas.iter().map(Vec::len).sum::<usize>());
    buf.extend_from_slice(MAGIC);
    for v in [VERSION, pages as u32, b.names.len() as u32, occs.len() as u32, b.svgs.len() as u32] {
        put(&mut buf, v);
    }
    for o in &offs {
        put(&mut buf, *o);
    }
    for (_, r, n) in &occs {
        for v in r {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        put(&mut buf, *n);
    }
    let mut mpos = pos;
    for (n, m) in b.names.iter().zip(&metas) {
        put(&mut buf, mpos);
        put(&mut buf, m.len() as u32);
        put(&mut buf, svg_off[n.svg as usize]);
        put(&mut buf, b.svgs[n.svg as usize].len() as u32);
        mpos += m.len() as u32;
    }
    for s in &b.svgs {
        buf.extend_from_slice(s);
    }
    for m in &metas {
        buf.extend_from_slice(m);
    }
    let tmp = dir.join("chem.bin.tmp");
    std::fs::write(&tmp, buf)?;
    std::fs::rename(&tmp, bin_path(dir))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Occ {
    pub rect: [f32; 4],
    pub name: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub smiles: String,
    pub formula: String,
    pub mass: String,
}

/// Read side: only the page offsets are in memory; occurrences, entries and SVGs are read on demand.
pub struct Store {
    file: File,
    offs: Vec<u32>,
    names: u32,
    occ_base: u64,
    idx_base: u64,
}

impl Store {
    pub fn open(dir: &Path) -> Option<Store> {
        let file = File::open(bin_path(dir)).ok()?;
        let mut head = [0u8; 24];
        file.read_exact_at(&mut head, 0).ok()?;
        let u = |i: usize| u32::from_le_bytes(head[i..i + 4].try_into().unwrap());
        if &head[..4] != MAGIC || u(4) != VERSION {
            return None;
        }
        let (pages, names, nocc) = (u(8) as usize, u(12), u(16) as u64);
        let mut raw = vec![0u8; 4 * (pages + 1)];
        file.read_exact_at(&mut raw, 24).ok()?;
        let offs = raw.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        let occ_base = 24 + raw.len() as u64;
        Some(Store { file, offs, names, occ_base, idx_base: occ_base + nocc * OCC_REC as u64 })
    }

    pub fn name_count(&self) -> u32 {
        self.names
    }

    pub fn occ_count(&self) -> usize {
        self.offs.last().copied().unwrap_or(0) as usize
    }

    fn read_occs(&self, a: u32, b: u32) -> Vec<Occ> {
        let mut raw = vec![0u8; (b - a) as usize * OCC_REC];
        if self.file.read_exact_at(&mut raw, self.occ_base + a as u64 * OCC_REC as u64).is_err() {
            return vec![];
        }
        raw.chunks_exact(OCC_REC)
            .map(|c| {
                let f = |i: usize| f32::from_le_bytes(c[i * 4..i * 4 + 4].try_into().unwrap());
                Occ { rect: [f(0), f(1), f(2), f(3)], name: u32::from_le_bytes(c[16..20].try_into().unwrap()) }
            })
            .collect()
    }

    pub fn occs_on(&self, page: u32) -> Vec<Occ> {
        match self.offs.get(page as usize).zip(self.offs.get(page as usize + 1)) {
            Some((&a, &b)) => self.read_occs(a, b),
            None => vec![],
        }
    }

    /// Every occurrence with its page (for `:chem`; read once, dropped by the caller).
    pub fn all_occs(&self) -> Vec<(u32, Occ)> {
        let all = self.read_occs(0, self.occ_count() as u32);
        let mut out = Vec::with_capacity(all.len());
        for p in 0..self.offs.len().saturating_sub(1) {
            for k in self.offs[p]..self.offs[p + 1] {
                out.push((p as u32, all[k as usize]));
            }
        }
        out
    }

    fn index(&self, name: u32) -> Option<[u32; 4]> {
        if name >= self.names {
            return None;
        }
        let mut raw = [0u8; IDX_REC];
        self.file.read_exact_at(&mut raw, self.idx_base + name as u64 * IDX_REC as u64).ok()?;
        let u = |i: usize| u32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
        Some([u(0), u(1), u(2), u(3)])
    }

    pub fn entry(&self, name: u32) -> Option<Entry> {
        let [mo, ml, ..] = self.index(name)?;
        let mut raw = vec![0u8; ml as usize];
        self.file.read_exact_at(&mut raw, mo as u64).ok()?;
        let s = String::from_utf8(raw).ok()?;
        let mut p = s.split('\0');
        Some(Entry { name: p.next()?.into(), smiles: p.next()?.into(), formula: p.next()?.into(), mass: p.next()?.into() })
    }

    pub fn svg(&self, name: u32) -> Option<Vec<u8>> {
        let [_, _, so, sl] = self.index(name)?;
        let mut raw = vec![0u8; sl as usize];
        self.file.read_exact_at(&mut raw, so as u64).ok()?;
        Some(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::previews::{PLine, W};

    fn line(y: f32, words: &[&str]) -> PLine {
        let mut x = 10.0;
        let ws = words
            .iter()
            .map(|t| {
                let w = W { t: t.to_string(), x0: x, x1: x + 6.0 * t.len() as f32 };
                x = w.x1 + 4.0;
                w
            })
            .collect();
        PLine { words: ws, y0: y, y1: y + 10.0, size: 10.0, bold: false }
    }

    fn page(lines: Vec<PLine>) -> PageIn {
        PageIn { page: 0, w: 600.0, h: 800.0, lines, images: vec![] }
    }

    fn found(lines: Vec<PLine>) -> Vec<String> {
        let mut c = Collector::default();
        extract_page(&page(lines), &mut c);
        let mut v: Vec<String> = c.occs.iter().map(|o| c.strs[o.forms[0] as usize].clone()).collect();
        v.sort();
        v
    }

    #[test]
    fn positives() {
        for ok in ["2-methylpropan-1-ol", "(R)-2-butanol", "pyrrole", "triphenylphosphine", "N,N-dimethylformamide", "1H-pyrrole", "benzaldehyde", "pent-2-ene", "Pyrrole", "(2R,3S)-2,3-dihydroxybutanoic"] {
            assert!(name_like(ok), "{ok}");
        }
    }

    #[test]
    fn negatives() {
        for bad in ["line", "state", "determine", "control", "THF", "CH3CH2OH", "H2O", "sp3", "10-fold", "the", "2.5", "1234", "polypyrrole", "x-ray", "Angew.Chem.", "e.g.", "3-dimensional", "alkyl", "methyl", "6-31G(d)", "NaCl"] {
            assert!(!name_like(bad), "{bad}");
        }
    }

    #[test]
    fn edges() {
        assert_eq!(strip_edges("(pyrrole),"), ("pyrrole".into(), true));
        assert_eq!(strip_edges("pyrrole)."), ("pyrrole".into(), true));
        assert_eq!(strip_edges("(2-methyl)propane"), ("(2-methyl)propane".into(), false));
        assert_eq!(strip_edges("\u{201c}pyrrole\u{201d}"), ("pyrrole".into(), false));
        assert_eq!(strip_edges("(R)-butanol"), ("(R)-butanol".into(), false));
    }

    #[test]
    fn finds_names_in_prose() {
        let f = found(vec![line(0.0, &["We", "treated", "pyrrole", "(THF)", "with", "2-methylpropan-1-ol,", "then", "triphenylphosphine", "oxide."]), line(12.0, &["The", "line", "was", "defined", "in", "the", "state", "of", "phosphorus."])]);
        assert!(f.contains(&"pyrrole".to_string()));
        assert!(f.contains(&"THF".to_string()));
        assert!(f.contains(&"2-methylpropan-1-ol".to_string()));
        assert!(f.contains(&"triphenylphosphine".to_string()));
        assert!(f.contains(&"triphenylphosphine oxide".to_string()));
        assert!(f.contains(&"phosphorus".to_string()));
        assert!(!f.iter().any(|s| s == "line" || s == "state" || s == "defined"));
    }

    #[test]
    fn hyphen_rejoin_offers_both_forms() {
        let mut c = Collector::default();
        extract_page(&page(vec![line(0.0, &["see", "2-methyl-"]), line(12.0, &["propan-1-ol", "in", "water"])]), &mut c);
        let o = c.occs.iter().find(|o| c.strs[o.forms[0] as usize].contains("propan")).expect("joined");
        assert_eq!(c.strs[o.forms[0] as usize], "2-methylpropan-1-ol");
        assert_eq!(c.strs[o.forms[1] as usize], "2-methyl-propan-1-ol");
        assert_eq!(o.rects.len(), 2, "one rectangle per line");
        // a locant before the break keeps the hyphen first
        let mut c = Collector::default();
        extract_page(&page(vec![line(0.0, &["butan-2-"]), line(12.0, &["ol", "is"])]), &mut c);
        let o = c.occs.iter().find(|o| c.strs[o.forms[0] as usize].contains("butan")).expect("joined");
        assert_eq!(c.strs[o.forms[0] as usize], "butan-2-ol");
    }

    #[test]
    fn plurals_and_second_words() {
        let mut c = Collector::default();
        extract_page(&page(vec![line(0.0, &["many", "pyrroles", "and", "acetic", "acid", "or", "ethyl", "acetate"])]), &mut c);
        for want in ["pyrroles", "pyrrole", "acetic acid", "ethyl acetate"] {
            assert!(c.strs.iter().any(|s| s == want), "{want}");
        }
    }

    #[test]
    fn stop_list_and_punctuation_break() {
        assert!(!found(vec![line(0.0, &["alcohol", "determine", "protocol"])]).iter().any(|s| s == "alcohol" || s == "determine" || s == "protocol"));
        // a comma ends the phrase: "pyrrole, acid" is not one name
        assert!(!found(vec![line(0.0, &["pyrrole,", "acid"])]).iter().any(|s| s.contains(' ')));
    }

    #[test]
    fn heavy_atom_count() {
        assert_eq!(heavy_atoms("CC(C)CO"), 5);
        assert_eq!(heavy_atoms("ClC(Cl)Cl"), 4);
        assert_eq!(heavy_atoms("c1ccc[nH]1"), 5);
        assert_eq!(heavy_atoms("[H]C([H])([H])[Na+]"), 2);
        assert_eq!(heavy_atoms("C[Si](C)(C)Br"), 5);
    }

    #[test]
    fn opsin_alignment() {
        assert_eq!(parse_opsin("c1ccc[nH]1\n\nCCO\n", 3).unwrap(), vec![Some("c1ccc[nH]1".into()), None, Some("CCO".into())]);
        assert_eq!(parse_opsin("CCO\n", 3).unwrap().len(), 3, "missing trailing rows are failures");
        assert!(parse_opsin("a\nb\nc\n", 2).is_err());
    }

    #[test]
    fn svg_is_reduced_to_the_molecule() {
        let raw = "<?xml version=\"1.0\"?>\n<svg version=\"1.1\" id=\"topsvg\" width=\"200px\" height=\"200px\" viewBox=\"0 0 100 100\">\n<title>0 - Open Babel Depiction</title>\n<g transform=\"translate(0,0)\">\n<svg width=\"100\" height=\"100\" x=\"0\" y=\"0\" viewBox=\"0 0 144.7 141.5\"\nfont-family=\"Helvetica\" stroke=\"rgb(76,76,76)\">\n<line x1=\"1\" y1=\"2\" x2=\"3\" y2=\"4\" opacity=\"1.0\" stroke=\"rgb(76,76,76)\"/>\n<text x=\"1\" y=\"2\" font-size=\"16\" ></text>\n<text x=\"1\" y=\"2\" fill=\"rgb(76,76,76)\">NH</text>\n</svg>\n</g>\n<text>0</text>\n</svg>\n";
        let s = tidy_svg(raw).unwrap();
        assert!(s.contains("viewBox=\"0 0 144.7 141.5\"") && s.contains("NH") && !s.contains("rgb(76") && !s.contains("Depiction") && !s.contains("></text>"));
        assert!(s.matches("<svg").count() == 1);
    }

    #[test]
    fn chem_bin_round_trip() {
        let dir = std::env::temp_dir().join(format!("strata-chem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let b = Built {
            names: vec![
                NameEnt { name: "pyrrole".into(), smiles: "c1ccc[nH]1".into(), formula: "C4H5N".into(), mass: "67.09".into(), svg: 0 },
                NameEnt { name: "1H-pyrrole".into(), smiles: "c1ccc[nH]1".into(), formula: "C4H5N".into(), mass: "67.09".into(), svg: 0 },
                NameEnt { name: "phosphorus".into(), smiles: "[P]".into(), formula: "P".into(), mass: "30.97".into(), svg: 1 },
            ],
            svgs: vec![b"<svg>a</svg>".to_vec(), b"<svg>P</svg>".to_vec()],
            occs: vec![(0, [1.0, 2.0, 3.0, 4.0], 0), (0, [5.0, 6.0, 7.0, 8.0], 0), (3, [9.0, 9.0, 9.5, 9.5], 2), (3, [1.0, 20.0, 2.0, 21.0], 1)],
            ..Default::default()
        };
        write(&dir, &b, 5).unwrap();
        let s = Store::open(&dir).unwrap();
        assert_eq!((s.name_count(), s.occ_count()), (3, 4));
        assert_eq!(s.occs_on(0).len(), 2);
        assert!(s.occs_on(1).is_empty() && s.occs_on(2).is_empty() && s.occs_on(99).is_empty());
        assert_eq!(s.occs_on(3)[0], Occ { rect: [9.0, 9.0, 9.5, 9.5], name: 2 });
        let e = s.entry(1).unwrap();
        assert_eq!((e.name.as_str(), e.smiles.as_str(), e.formula.as_str(), e.mass.as_str()), ("1H-pyrrole", "c1ccc[nH]1", "C4H5N", "67.09"));
        assert_eq!(s.svg(0).unwrap(), s.svg(1).unwrap(), "one svg shared by two names");
        assert_eq!(s.svg(2).unwrap(), b"<svg>P</svg>");
        assert!(s.entry(3).is_none());
        assert_eq!(s.all_occs().iter().map(|o| o.0).collect::<Vec<_>>(), vec![0, 0, 3, 3]);
        // a file of another version is ignored
        let mut raw = std::fs::read(bin_path(&dir)).unwrap();
        raw[4] = 99;
        std::fs::write(bin_path(&dir), raw).unwrap();
        assert!(Store::open(&dir).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
