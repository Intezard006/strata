# strata

A keyboard-driven PDF and EPUB reader for Wayland, made for studying from textbooks. It works like
[zathura](https://pwmt.org/projects/zathura/), with extra tools for finding your way around long,
technical books. Written in Rust.

![Two dark, see-through pages side by side over a grey wallpaper](docs/images/reading.png)

## Features

- **Preview without losing your place.** Hover a reference to an equation, theorem or figure to see it.
- **An index for books that don't have one**, plus OCR for scanned pages.
- **Dark pages that keep photos natural.** One key switches back to the original look.
- **Highlights and notes** that export to Markdown or to a copy of the PDF.
- **Bookmarks, marks and recent files**, and it reopens where you stopped.
- **Works with LaTeX**: reloads after each build and jumps between source and page (SyncTeX).
- **Chemical names** show their structure, formula and molar mass (optional).
- **Light on resources**: no polling and a capped cache.

Every equation, theorem, definition and figure in the book, in one searchable list (`gp`):

![List of definitions, theorems, equations and figures](docs/images/previews.png)

## Install

You need Linux with a Wayland compositor. strata is written for Hyprland; blur and a few window features
only work there.

**Arch Linux, ready-made package** (64-bit Intel or AMD):

```sh
curl -LO https://github.com/Intezard006/strata/releases/latest/download/strata-x86_64.pkg.tar.zst
sudo pacman -U strata-x86_64.pkg.tar.zst
```

**Arch Linux, from source:**

```sh
git clone https://github.com/Intezard006/strata.git
cd strata/packaging
makepkg -si
```

**Other distributions:** install Rust, clang, make, pkg-config and the development files for SQLite,
D-Bus, fontconfig, Wayland and libxkbcommon. Then:

```sh
git clone https://github.com/Intezard006/strata.git
cd strata
cargo build --release
install -Dm755 target/release/strata ~/.local/bin/strata
```

**Optional programs:**

| Program | Needed for |
| --- | --- |
| `wl-clipboard` | copying text and images |
| `ocrmypdf` | OCR for scanned books |
| `tesseract` | copying text from a selected area |
| `synctex` (TeX Live) | jumping between LaTeX source and PDF |
| `java`, `obabel` and the OPSIN jar | [chemical structures](docs/MANUAL.md#chemical-names) |

## Use

```sh
strata book.pdf
```

Press `F1` for every key and command, or `Ctrl-p` to search them. These cover most reading:

| Keys | Action |
| --- | --- |
| `j` `k` | Scroll |
| `J` `K` | Next or previous page |
| `gg` `G` | First or last page |
| `/` then `n` `N` | Search, next hit, previous hit |
| `Tab` | Index |
| `p` | Preview a reference |
| `gp` | List equations, theorems and figures |
| `Ctrl-o` | Jump back |
| `s` `a` | Fit width, fit page |
| `d` | Two pages side by side |
| `Ctrl-r` | Switch between dark and original colours |
| drag, then `y` or `H` | Copy or highlight the selected text |
| `gb` | Bookmarks (`:bmark NAME` adds one) |
| `go` | Browse files |
| `q` | Quit |

## Configure

Copy the commented example, then edit it:

```sh
mkdir -p ~/.config/strata
cp stratarc.example ~/.config/strata/stratarc
```

It covers colours, keys, scrolling, OCR and more. `:set` changes an option while strata is running.

For the see-through look in the screenshot:

```
set default-bg "#00000099"
set recolor-lightcolor "rgba(0,0,0,0)"
```

## More

- [Manual](docs/MANUAL.md): every feature in detail, including vimtex setup and D-Bus control
- [Example config](stratarc.example)

## Licence

strata is licensed under the [GNU AGPL](LICENSE), version 3 or later. It reads documents with
[MuPDF](https://mupdf.com), which is also under the AGPL. The copy of softbuffer in `vendor/` keeps its own MIT or Apache 2.0 licence.
