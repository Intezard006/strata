//! File browser logic for `:browse`: directory listing, sorting and a bounded recursive walk.
//! Pure functions over the filesystem; the app turns the entries into picker rows and drops them
//! when the picker closes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Extensions (lowercase) the reader can open.
pub const EXTS: &[&str] = &["pdf", "epub", "xps", "oxps", "cbz", "fb2", "mobi", "djvu"];
pub const WALK_CAP: usize = 20_000;
pub const WALK_DEPTH: usize = 8;
const SKIP_DIRS: &[&str] = &[".git", "node_modules", ".cache", "target"];

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// Lossy file name (list mode) or path relative to the walk root (walk mode).
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    /// Modification time, seconds since the epoch (0 when unknown).
    pub mtime: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sort {
    Name,
    Modified,
    Recent,
}

impl Sort {
    pub fn next(self) -> Sort {
        match self {
            Sort::Name => Sort::Modified,
            Sort::Modified => Sort::Recent,
            Sort::Recent => Sort::Name,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Sort::Name => "name",
            Sort::Modified => "modified",
            Sort::Recent => "recent",
        }
    }

    pub fn parse(s: &str) -> Option<Sort> {
        match s {
            "name" => Some(Sort::Name),
            "modified" => Some(Sort::Modified),
            "recent" => Some(Sort::Recent),
            _ => None,
        }
    }
}

fn openable(name: &str) -> bool {
    Path::new(name).extension().and_then(|e| e.to_str()).is_some_and(|e| EXTS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

fn mtime_of(m: &std::fs::Metadata) -> i64 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64)
}

/// One `read_dir` plus one `metadata` per kept entry. Only an unreadable directory is an error.
pub fn list_dir(dir: &Path, show_hidden: bool, sort: Sort, recent: &[PathBuf]) -> Result<Vec<Entry>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut v = Vec::new();
    for de in rd.flatten() {
        let name = de.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let path = de.path();
        // follows symlinks; a broken link errors and is skipped
        let Ok(md) = std::fs::metadata(&path) else { continue };
        let is_dir = md.is_dir();
        if !is_dir && !(md.is_file() && openable(&name)) {
            continue;
        }
        v.push(Entry { name, path, is_dir, mtime: mtime_of(&md) });
    }
    sort_entries(&mut v, sort, recent);
    Ok(v)
}

/// Folders first, then by `sort`. Uses the mtime collected during listing.
pub fn sort_entries(v: &mut [Entry], sort: Sort, recent: &[PathBuf]) {
    let pos: HashMap<&Path, usize> = if sort == Sort::Recent { recent.iter().enumerate().map(|(i, p)| (p.as_path(), i)).collect() } else { HashMap::new() };
    v.sort_by_cached_key(|e| {
        let lower = e.name.to_lowercase();
        let (a, b) = match sort {
            Sort::Name => (0, 0),
            Sort::Modified => (0, -e.mtime),
            Sort::Recent => (pos.get(e.path.as_path()).map_or(i64::MAX, |&i| i as i64), 0),
        };
        (!e.is_dir, a, b, lower)
    });
}

/// Recursive search below `root`: openable files only, iterative, bounded by `cap` results and
/// `max_depth` levels, stopped by `cancel`. Directory symlinks are not followed.
pub fn walk(root: &Path, show_hidden: bool, cancel: &AtomicBool, cap: usize, max_depth: usize) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for de in rd.flatten() {
            if cancel.load(Ordering::Relaxed) || out.len() >= cap {
                return finish(out);
            }
            let name = de.file_name().to_string_lossy().into_owned();
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let Ok(ft) = de.file_type() else { continue };
            if ft.is_dir() {
                if depth + 1 < max_depth && !SKIP_DIRS.contains(&name.as_str()) {
                    stack.push((de.path(), depth + 1));
                }
            } else if openable(&name) {
                let Ok(md) = de.metadata().and_then(|m| if m.file_type().is_symlink() { std::fs::metadata(de.path()) } else { Ok(m) }) else { continue };
                if !md.is_file() {
                    continue;
                }
                let path = de.path();
                let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned();
                out.push(Entry { name: rel, path, is_dir: false, mtime: mtime_of(&md) });
            }
        }
    }
    finish(out)
}

fn finish(mut v: Vec<Entry>) -> Vec<Entry> {
    v.sort_by_cached_key(|e| e.name.to_lowercase());
    v
}

/// The containing directory; `/` stays `/`.
pub fn parent(dir: &Path) -> PathBuf {
    dir.parent().filter(|p| !p.as_os_str().is_empty()).map_or_else(|| dir.to_path_buf(), Path::to_path_buf)
}

/// Resolve a `:browse` argument: `~` expands to `home`, relative paths are taken against `base`.
pub fn resolve_dir(arg: &str, base: &Path, home: &Path) -> PathBuf {
    let arg = arg.trim();
    let p = if arg == "~" {
        home.to_path_buf()
    } else if let Some(r) = arg.strip_prefix("~/") {
        home.join(r)
    } else {
        PathBuf::from(arg)
    };
    if p.is_relative() { base.join(p) } else { p }
}

/// `$HOME` shown as `~`.
pub fn tilde(dir: &Path, home: &Path) -> String {
    if !home.as_os_str().is_empty() {
        if let Ok(r) = dir.strip_prefix(home) {
            return if r.as_os_str().is_empty() { "~".into() } else { format!("~/{}", r.display()) };
        }
    }
    dir.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Tmp {
            let p = std::env::temp_dir().join(format!("strata-browse-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
        fn touch(&self, rel: &str) {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"x").unwrap();
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names(v: &[Entry]) -> Vec<&str> {
        v.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn filters_and_sorts_folders_first() {
        let t = Tmp::new("list");
        for f in ["b.pdf", "A.PDF", "c.txt", ".hid.pdf", "Study\\ Material_Phospholes_2026.pdf", "x.EPUB"] {
            t.touch(f);
        }
        fs::create_dir(t.0.join("zdir")).unwrap();
        fs::create_dir(t.0.join(".hdir")).unwrap();
        let v = list_dir(&t.0, false, Sort::Name, &[]).unwrap();
        assert_eq!(names(&v), ["zdir", "A.PDF", "b.pdf", "Study\\ Material_Phospholes_2026.pdf", "x.EPUB"]);
        assert!(v[0].is_dir && !v[1].is_dir);
        let v = list_dir(&t.0, true, Sort::Name, &[]).unwrap();
        assert!(names(&v).contains(&".hdir") && names(&v).contains(&".hid.pdf"));
        assert_eq!(v.iter().find(|e| e.name.starts_with("Study")).unwrap().path, t.0.join("Study\\ Material_Phospholes_2026.pdf"));
    }

    #[test]
    fn empty_and_unopenable_only() {
        let t = Tmp::new("empty");
        assert!(list_dir(&t.0, false, Sort::Name, &[]).unwrap().is_empty());
        t.touch("a.txt");
        t.touch("b.rs");
        assert!(list_dir(&t.0, false, Sort::Name, &[]).unwrap().is_empty());
        assert!(list_dir(&t.0.join("missing"), false, Sort::Name, &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_round_trip() {
        use std::os::unix::ffi::OsStrExt;
        let t = Tmp::new("nonutf");
        let raw = std::ffi::OsStr::from_bytes(b"bad\xff\xfename.pdf");
        let p = t.0.join(raw);
        fs::write(&p, b"x").unwrap();
        let v = list_dir(&t.0, false, Sort::Name, &[]).unwrap();
        assert_eq!(v.len(), 1);
        assert!(v[0].name.contains('\u{fffd}'));
        assert_eq!(v[0].path, p);
        assert!(v[0].path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks() {
        let t = Tmp::new("sym");
        t.touch("real.pdf");
        fs::create_dir(t.0.join("d")).unwrap();
        std::os::unix::fs::symlink(t.0.join("real.pdf"), t.0.join("link.pdf")).unwrap();
        std::os::unix::fs::symlink(t.0.join("gone.pdf"), t.0.join("broken.pdf")).unwrap();
        std::os::unix::fs::symlink(&t.0, t.0.join("d/loop")).unwrap();
        let v = list_dir(&t.0, false, Sort::Name, &[]).unwrap();
        assert_eq!(names(&v), ["d", "link.pdf", "real.pdf"]);
        let c = AtomicBool::new(false);
        let w = walk(&t.0, false, &c, WALK_CAP, WALK_DEPTH);
        assert_eq!(names(&w), ["link.pdf", "real.pdf"], "loop is not followed, nothing duplicated");
    }

    #[test]
    fn sort_modes() {
        let mk = |n: &str, d: bool, m: i64| Entry { name: n.into(), path: PathBuf::from(format!("/x/{n}")), is_dir: d, mtime: m };
        let base = vec![mk("b.pdf", false, 10), mk("a.pdf", false, 5), mk("c.pdf", false, 99), mk("dir", true, 1)];
        let mut v = base.clone();
        sort_entries(&mut v, Sort::Modified, &[]);
        assert_eq!(names(&v), ["dir", "c.pdf", "b.pdf", "a.pdf"]);
        let mut v = base.clone();
        sort_entries(&mut v, Sort::Recent, &[PathBuf::from("/x/c.pdf"), PathBuf::from("/x/a.pdf")]);
        assert_eq!(names(&v), ["dir", "c.pdf", "a.pdf", "b.pdf"]);
        assert_eq!(Sort::Name.next().next().next(), Sort::Name);
    }

    #[test]
    fn walk_skips_caps_and_cancels() {
        let t = Tmp::new("walk");
        for f in ["a.pdf", "s/b.pdf", "s/t/c.pdf", ".git/x.pdf", "node_modules/y.pdf", "target/z.pdf", ".h/q.pdf", "n.txt", "s/t/u/d.pdf"] {
            t.touch(f);
        }
        let c = AtomicBool::new(false);
        let w = walk(&t.0, false, &c, WALK_CAP, WALK_DEPTH);
        assert_eq!(names(&w), ["a.pdf", "s/b.pdf", "s/t/c.pdf", "s/t/u/d.pdf"]);
        assert!(names(&walk(&t.0, true, &c, WALK_CAP, WALK_DEPTH)).contains(&".h/q.pdf"));
        assert_eq!(walk(&t.0, false, &c, 2, WALK_DEPTH).len(), 2);
        let d = walk(&t.0, false, &c, WALK_CAP, 2);
        assert_eq!(names(&d), ["a.pdf", "s/b.pdf"], "depth 2 reads root and one level below");
        c.store(true, Ordering::Relaxed);
        assert!(walk(&t.0, false, &c, WALK_CAP, WALK_DEPTH).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_dir_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let t = Tmp::new("perm");
        let d = t.0.join("locked");
        fs::create_dir(&d).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0)).unwrap();
        if fs::read_dir(&d).is_ok() {
            fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
            return; // running as root
        }
        assert!(list_dir(&d, false, Sort::Name, &[]).is_err());
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn paths() {
        assert_eq!(parent(Path::new("/")), PathBuf::from("/"));
        assert_eq!(parent(Path::new("/a/b")), PathBuf::from("/a"));
        assert_eq!(parent(Path::new("/a")), PathBuf::from("/"));
        let (base, home) = (Path::new("/doc"), Path::new("/home/u"));
        assert_eq!(resolve_dir("~/x", base, home), PathBuf::from("/home/u/x"));
        assert_eq!(resolve_dir("~", base, home), PathBuf::from("/home/u"));
        assert_eq!(resolve_dir("rel/y", base, home), PathBuf::from("/doc/rel/y"));
        assert_eq!(resolve_dir("/abs", base, home), PathBuf::from("/abs"));
        assert_eq!(tilde(Path::new("/home/u/Study"), home), "~/Study");
        assert_eq!(tilde(Path::new("/home/u"), home), "~");
        assert_eq!(tilde(Path::new("/etc"), home), "/etc");
    }
}
