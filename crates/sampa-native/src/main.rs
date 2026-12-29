//! Sampa native (Path C) — entry point.
//!
//! **N0** proved the pipeline (PTY → `alacritty_terminal` → `glyphon`) in a native
//! window. **N1** is filling in the "real terminal" contract; this file currently
//! covers the renderer's **color + cursor** pass:
//!
//! - a solid-quad wgpu pass draws per-cell **background colors** and a **block
//!   cursor** (aligned to the measured monospace advance);
//! - `glyphon` rich-text draws per-cell **foreground colors** with bold/italic;
//! - ANSI named/indexed/truecolor are resolved against a built-in 256-color palette,
//!   honoring any OSC 4/10/11 overrides the VT engine has recorded.
//!
//! Still N1-pending: full keyboard encoding (DECCKM/CSI-u), mouse, selection,
//! scrollback scrolling, underline/strikethrough, damage-tracked redraw.
//!
//! Modes: `sampa` (window), `sampa --smoke` (headless wiring check),
//! `sampa --capture <png>` (offscreen render of a color demo — CI screenshot / proof),
//! `sampa --bench [MiB]` (headless VT ingest throughput benchmark — docs/perf.md),
//! `sampa --complete-options <cmd>` (a command's options, for the shell integration's
//! fallback Tab completion — complete_options.rs).

mod complete_options;
mod credits;
mod folder_badges;
mod smoke;

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;

use alacritty_terminal::event::{Event as TermEvent, EventListener, VoidListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionRange, SelectionType};
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use sampa_palette::list_executables;
use accesskit::{Node as AccessNode, NodeId as AccessNodeId, Role as AccessRole, Tree as AccessTree, TreeUpdate};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::Processor;
use alacritty_terminal::vte::ansi::{Color as AnsiColor, CursorShape, NamedColor, Rgb};
use anyhow::Result;
use folder_badges::{badge_offset, is_file_uri, Badge, FolderBadges};
use bytemuck::{Pod, Zeroable};
use glyphon::cosmic_text::Align;
use glyphon::{
    Attrs, Buffer, Cache, Color, Family, FontSystem, Metrics, Resolution, Shaping, Style,
    SwashCache, TextArea, TextAtlas, TextBounds, TextRenderer, Viewport, Weight, Wrap,
};
use pty_core::pty::{spawn, PtyEvent, PtyHandle, SpawnConfig};
use sampa_config::CursorStyle;
use sampa_dfdec::{parse_df, FsUsage};
use sampa_dumap::DuNode;
use sampa_freemem::{parse_free, FreeInfo};
use sampa_ghhelp::{parse_gh_description, parse_gh_help, GhCommand};
use sampa_cargohelp::{parse_cargo_help, CargoCommand};
use sampa_npmhelp::parse_npm_help;
use sampa_dockerhelp::{parse_docker_help, DockerCommand};
use sampa_kubectlhelp::{parse_kubectl_help, KubectlCommand};
use sampa_helmhelp::{parse_helm_help, HelmCommand};
use sampa_awshelp::{parse_aws_help, strip as aws_strip};
use sampa_urlpreview::{fetch_preview, Fetch, Fetched, Preview, PreviewKind};
use sampa_uptimedec::{parse_uptime, UptimeInfo};
use sampa_netdec::{parse_ss, Conn};
use sampa_gitdec::{parse_status, Change, GitStatus};
use sampa_pingdec::{parse_ping, PingReport};
use sampa_fsnav::{list_subdirs, relativize, Dir};
use sampa_ps_decorate::{
    decorate_scrollback, group_rows, header_kind, parse_enrich, resolve_level, Group, GroupView,
    HeaderKind, Level, PsDetail, Quiet, WidthThresholds, ENRICH_FORMAT,
};
use wgpu::util::DeviceExt;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, KeyLocation, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Window, WindowAttributes, WindowId};

// --- Fixed metrics (N1: single monospace font) -------------------------------
const FONT_SIZE: f32 = 15.0;
const LINE_HEIGHT: f32 = 18.0;
const PAD: f32 = 6.0;
/// Height of the visual tab bar, shown only when more than one tab is open.
const TAB_BAR_H: f32 = 26.0;
/// Width of the "+" new-tab button at the right of the tab bar (a square cell).
const NEW_TAB_W: f32 = TAB_BAR_H;
/// Size of the help overlay's ✕ close button (a square in the top-right corner).
const HELP_CLOSE_W: f32 = 20.0;
/// Height of the search bar (overlaid at the bottom while search is open).
const SEARCH_H: f32 = 22.0;
/// Highlight backgrounds for search matches (all) and the current match.
const SEARCH_MATCH_BG: [u8; 3] = [0x66, 0x5c, 0x1e];
const SEARCH_CURRENT_BG: [u8; 3] = [0xe0, 0xa0, 0x22];
/// Cap on matches tracked per search, to bound work on huge scrollback.
const SEARCH_MAX_MATCHES: usize = 2000;
/// Command palette: rows shown at once, and the cap on ranked results kept (spec §5).
const PALETTE_VISIBLE: usize = 10;
const PALETTE_MAX: usize = 60;
/// Man panel: the most body lines shown at once (fewer if the window is short).
const MAN_VISIBLE: usize = 18;
/// How long the visual bell border flashes.
const BELL_FLASH: std::time::Duration = std::time::Duration::from_millis(120);
/// How long a transient toast stays up, by severity: a quiet note goes away quickly, an
/// error lingers long enough to read without covering the grid for long.
const TOAST_NOTE: std::time::Duration = std::time::Duration::from_millis(1800);
const TOAST_ERROR: std::time::Duration = std::time::Duration::from_secs(4);
/// The accent an error toast wears (the same warn red the AI overlay uses).
const TOAST_WARN: [u8; 3] = [0xe0, 0x6c, 0x75];
/// Preview panel: max body lines shown, and the debounce before a settled line runs.
const PREVIEW_VISIBLE: usize = 12;
const PREVIEW_DEBOUNCE_MS: u64 = 550;
/// `ps` enhancement panel (spec-ps-native-1a.md): max decorated rows shown at once.
const PS_VISIBLE: usize = 18;
/// Pixel width of the divider drawn between split panes.
const DIVIDER: f32 = 2.0;
/// Heat bands for the `%CPU`/`%MEM` columns (spec §7): 1–5 % green, 5–10 % yellow, >10 % red.
/// Below 1 % uses the theme foreground; an elided zero (`–`) renders muted.
const HEAT_GREEN: [u8; 3] = [0x98, 0xc3, 0x79];
const HEAT_YELLOW: [u8; 3] = [0xe5, 0xc0, 0x7b];
const HEAT_ORANGE: [u8; 3] = [0xd1, 0x9a, 0x66];
const HEAT_RED: [u8; 3] = [0xe0, 0x6c, 0x75];
const HEAT_BLUE: [u8; 3] = [0x61, 0xaf, 0xef];

/// Colour a socket by its connection state (spec-netstat-table.md §4): listening/unconnected
/// green (waiting), established blue (active), teardown states (`*WAIT`/`CLOS*`) orange.
/// `muted` is the caller's fallback for anything else. Colour is redundant with the state text.
fn net_state_color(state: &str, muted: [u8; 3]) -> [u8; 3] {
    let s = state.to_ascii_uppercase();
    if s == "LISTEN" || s == "UNCONN" {
        HEAT_GREEN
    } else if s == "ESTAB" {
        HEAT_BLUE
    } else if s.contains("WAIT") || s.starts_with("CLOS") || s == "LAST-ACK" || s == "CLOSING" {
        HEAT_ORANGE
    } else {
        muted
    }
}

/// Colour for a load-average bar by its load÷cores ratio (spec-load-gauge.md §4): green < 0.7,
/// yellow < 1.0, orange < 1.5, red ≥ 1.5 (≥ 1.0 means at/over capacity for that window).
fn load_band(ratio: f64) -> [u8; 3] {
    if ratio >= 1.5 {
        HEAT_RED
    } else if ratio >= 1.0 {
        HEAT_ORANGE
    } else if ratio >= 0.7 {
        HEAT_YELLOW
    } else {
        HEAT_GREEN
    }
}
/// Font-size bounds for zoom (Ctrl +/−/0).
const FONT_SIZE_MIN: f32 = 6.0;
const FONT_SIZE_MAX: f32 = 48.0;

/// An app-level keyboard action, bound to a chord via [`Keybindings`] and dispatched
/// centrally. The single source of truth for what the non-PTY keys do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    NewTab,
    CloseTab,
    NextTab,
    PrevTab,
    Copy,
    Paste,
    Search,
    Palette,
    ToggleMan,
    TogglePreview,
    EnhancePs,
    EnhancePsInplace,
    SplitRight,
    SplitDown,
    FocusPane,
    Ai,
    Explain,
    AnalyzeWindow,
    PreviewUrl,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Help,
}

/// Action metadata: `(action, config key, help label, default chord)`. The config key
/// is what a `[keybindings]` TOML entry overrides; the default chord is in the spec's
/// token form (rendered by [`prettify_chord`]). Order is the help overlay's §3a order,
/// with `Paste` last (shown as a §3b fixed row, not in §3a).
const ACTIONS: &[(Action, &str, &str, &str)] = &[
    (Action::NewTab, "new_tab", "New tab", "Ctrl+Shift+T"),
    (Action::CloseTab, "close_tab", "Close tab", "Ctrl+Shift+W"),
    (Action::NextTab, "next_tab", "Next tab", "Ctrl+Tab"),
    (Action::PrevTab, "prev_tab", "Previous tab", "Ctrl+Shift+Tab"),
    (Action::Copy, "copy", "Copy selection", "Ctrl+Shift+C"),
    (Action::Search, "search", "Find in terminal", "Ctrl+Shift+F"),
    (Action::Palette, "palette", "Command palette", "Ctrl+Shift+P"),
    (Action::ToggleMan, "toggle_man", "Toggle man-page panel", "Ctrl+Shift+M"),
    (Action::TogglePreview, "toggle_preview", "Toggle command preview", "Ctrl+Shift+E"),
    // Not Ctrl+Shift+E — sampa-config defaults `enhance_ps` there, but that chord is
    // toggle_preview here; the native default lives on Ctrl+Shift+D ("decorate").
    (Action::EnhancePs, "enhance_ps", "Enhance ps output (or cd tree picker)", "Ctrl+Shift+D"),
    (Action::EnhancePsInplace, "enhance_ps_inplace", "Toggle in-place ps colouring", "Ctrl+Shift+I"),
    (Action::SplitRight, "split_right", "Split pane to the right", "Ctrl+Shift+R"),
    (Action::SplitDown, "split_down", "Split pane below", "Ctrl+Shift+B"),
    (Action::FocusPane, "focus_pane", "Focus the next split pane", "Ctrl+Shift+O"),
    (Action::Ai, "ai", "Ask AI for a command", "Ctrl+Shift+A"),
    (Action::Explain, "explain", "Explain the command line", "Ctrl+Shift+X"),
    (Action::AnalyzeWindow, "analyze_window", "Screenshot the window & ask AI to review it", "Ctrl+Shift+G"),
    // Ctrl+Shift+L, not Ctrl+Shift+U — under a GTK/IME layer the latter is grabbed for
    // Unicode-codepoint entry (keeps the default consistent with the reference build).
    (Action::PreviewUrl, "preview_url", "Preview a URL on the line", "Ctrl+Shift+L"),
    (Action::ZoomIn, "zoom_in", "Zoom in", "Ctrl+Equal"),
    (Action::ZoomOut, "zoom_out", "Zoom out", "Ctrl+Minus"),
    (Action::ZoomReset, "zoom_reset", "Reset zoom", "Ctrl+0"),
    (Action::Help, "help", "This help", "Ctrl+Shift+Slash"),
    (Action::Paste, "paste", "Paste", "Ctrl+Shift+V"),
];

// --- XTWINOPS pixel/display metrics (§17 conformance) -------------------------
// alacritty answers only the char-size winop (CSI 18 t) and drops the pixel/report
// ones. esctest cross-checks that the pixel, char, and cell reports agree, so we
// report a fixed cell size and a nominal display size; the parser thread stays
// window-free. Exact match to the GPU-measured advance isn't tested — only that
// text-area px == chars × cell px, which these constants keep consistent.
const CELL_W_PX: u16 = 9; // ~ FONT_SIZE * 0.6
const CELL_H_PX: u16 = LINE_HEIGHT as u16; // 18
const DISPLAY_W_PX: u16 = 1920;
const DISPLAY_H_PX: u16 = 1080;
const DISPLAY_COLS: u16 = DISPLAY_W_PX / CELL_W_PX; // 213
const DISPLAY_ROWS: u16 = DISPLAY_H_PX / CELL_H_PX; // 60

// Default theme colors (dark). OSC 10/11 can override at runtime.
const DEFAULT_FG: [u8; 3] = [0xcd, 0xd6, 0xf4];
const DEFAULT_BG: [u8; 3] = [0x11, 0x11, 0x1b];
const SELECTION_BG: [u8; 3] = [0x3a, 0x40, 0x5a];

/// Standard ANSI 16-color palette (indices 0..15).
const ANSI16: [[u8; 3]; 16] = [
    [0x00, 0x00, 0x00], [0xcc, 0x00, 0x00], [0x4e, 0x9a, 0x06], [0xc4, 0xa0, 0x00],
    [0x34, 0x65, 0xa4], [0x75, 0x50, 0x7b], [0x06, 0x98, 0x9a], [0xd3, 0xd7, 0xcf],
    [0x55, 0x57, 0x53], [0xef, 0x29, 0x29], [0x8a, 0xe2, 0x34], [0xfc, 0xe9, 0x4f],
    [0x72, 0x9f, 0xcf], [0xad, 0x7f, 0xa8], [0x34, 0xe2, 0xe2], [0xee, 0xee, 0xec],
];

/// Fallback for [`Theme::badge`].
const BADGE: [u8; 3] = [0xc4, 0xa0, 0x00];

/// Render-time theme colors from config (the palette itself is loaded into the VT
/// color table so `resolve` reads it; these are the render defaults).
#[derive(Clone, Copy)]
struct Theme {
    fg: [u8; 3],
    bg: [u8; 3],
    selection: [u8; 3],
    cursor: [u8; 3],
    badge: [u8; 3], // Claude folders' badge: the theme's yellow, to stand apart from blue names
}

impl Default for Theme {
    fn default() -> Self {
        Theme { fg: DEFAULT_FG, bg: DEFAULT_BG, selection: SELECTION_BG, cursor: DEFAULT_FG, badge: BADGE }
    }
}

/// Build the render Theme from config colors.
fn theme_from(c: &sampa_config::Colors) -> Theme {
    Theme {
        fg: parse_hex(&c.foreground).unwrap_or(DEFAULT_FG),
        bg: parse_hex(&c.background).unwrap_or(DEFAULT_BG),
        selection: parse_hex(&c.selection).unwrap_or(SELECTION_BG),
        cursor: parse_hex(&c.cursor).unwrap_or(DEFAULT_FG),
        badge: parse_hex(&c.yellow).unwrap_or(BADGE),
    }
}

/// Parse `#rrggbb` into RGB.
fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let h = s.trim().strip_prefix('#').filter(|h| h.len() == 6)?;
    let n = u32::from_str_radix(h, 16).ok()?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

/// Build the OSC sequences that load config colors into the VT color table: OSC 4 for
/// the 16 ANSI slots, OSC 10/11/12 for fg/bg/cursor. Fed to the parser at startup so
/// `resolve` returns the themed colors (it consults the table first).
fn color_setup(c: &sampa_config::Colors) -> Vec<u8> {
    let mut out = Vec::new();
    let x2 = |v: u8| format!("{v:02x}{v:02x}");
    let mut osc = |prefix: String, hex: &str| {
        if let Some([r, g, b]) = parse_hex(hex) {
            out.extend_from_slice(
                format!("\x1b]{prefix}rgb:{}/{}/{}\x1b\\", x2(r), x2(g), x2(b)).as_bytes(),
            );
        }
    };
    let ansi = [
        &c.black, &c.red, &c.green, &c.yellow, &c.blue, &c.magenta, &c.cyan, &c.white,
        &c.bright_black, &c.bright_red, &c.bright_green, &c.bright_yellow, &c.bright_blue,
        &c.bright_magenta, &c.bright_cyan, &c.bright_white,
    ];
    for (i, hex) in ansi.iter().enumerate() {
        osc(format!("4;{i};"), hex);
    }
    osc("10;".into(), &c.foreground);
    osc("11;".into(), &c.background);
    osc("12;".into(), &c.cursor);
    out
}

/// The primary family from a CSS-style fallback list (first entry, quotes stripped).
fn primary_family(list: &str) -> String {
    list.split(',')
        .next()
        .unwrap_or("monospace")
        .trim()
        .trim_matches(['"', '\''])
        .to_string()
}

/// Resolve a family name to a `glyphon::Family`, honoring the CSS generics.
fn family_of(name: &str) -> Family<'_> {
    match name.to_ascii_lowercase().as_str() {
        "monospace" | "ui-monospace" | "" => Family::Monospace,
        "sans-serif" => Family::SansSerif,
        "serif" => Family::Serif,
        _ => Family::Name(name),
    }
}

/// Whether a character is likely to need font fallback — a script the primary monospace font
/// usually lacks (CJK ideographs, kana, Hangul, fullwidth/CJK punctuation, emoji & pictographs,
/// and mathematical operators like `∑`). Box-drawing, block elements and the Private Use Area
/// (Powerline / Nerd-Font glyphs) are deliberately excluded: a coding font normally covers them,
/// so a plain prompt doesn't get pushed onto the fallback path. Drives the per-pane shaping choice
/// — only a pane containing such a character needs Advanced shaping (which enables cosmic-text's
/// per-glyph fallback), so ordinary ASCII/Powerline panes keep the ligature setting intact.
fn needs_fallback_shaping(c: char) -> bool {
    matches!(c as u32,
        0x2200..=0x23FF        // Mathematical Operators, Miscellaneous Technical (∑ ∫ √ …)
        | 0x2600..=0x27BF      // Miscellaneous Symbols + Dingbats
        | 0x2B00..=0x2BFF      // Miscellaneous Symbols and Arrows
        | 0x3000..=0x303F      // CJK Symbols and Punctuation
        | 0x3040..=0x30FF      // Hiragana + Katakana
        | 0x3400..=0x9FFF      // CJK Unified Ideographs (+ Extension A)
        | 0xAC00..=0xD7AF      // Hangul Syllables
        | 0xF900..=0xFAFF      // CJK Compatibility Ideographs
        | 0xFF00..=0xFFEF      // Halfwidth and Fullwidth Forms
        | 0x1F000..=0x1FAFF    // emoji, pictographs, symbols supplements
    )
}

/// `--config FILE` override, set once at startup. When present it wins over the XDG path
/// for every reader (initial load, live-reload watcher, new tabs).
static CONFIG_OVERRIDE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// The native build's config file: the `--config` override if given, else
/// `$XDG_CONFIG_HOME/sampa2/config.toml` (falling back to `$HOME/.config/sampa2/config.toml`).
/// Deliberately separate from the shared `sampa-config` path (`…/sampa/…`) so this build's
/// config is independent of the origin.
fn config_path() -> Option<std::path::PathBuf> {
    if let Some(p) = CONFIG_OVERRIDE.get() {
        return Some(p.clone());
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("sampa2").join("config.toml"))
}

/// The raw config file text, if present.
fn config_text() -> Option<String> {
    std::fs::read_to_string(config_path()?).ok()
}

/// Parse the native-only top-level `opacity = <0..1>` key (background transparency),
/// ignoring comments. `None` if absent/malformed. This key isn't in the shared
/// `sampa-config` schema, so it's [`strip_native_keys`]-ped before that strict parse.
fn parse_opacity(text: &str) -> Option<f32> {
    text.lines().find_map(|l| {
        let l = l.split('#').next().unwrap_or("").trim();
        let rest = l.strip_prefix("opacity")?.trim_start().strip_prefix('=')?;
        rest.trim().parse::<f32>().ok()
    })
}

/// Parse the native-only top-level `folder_badges = true | false` key
/// (docs/spec-folder-badges.md). `None` if absent/malformed.
fn parse_folder_badges(text: &str) -> Option<bool> {
    text.lines().find_map(|l| {
        let (key, value) = l.split('#').next()?.split_once('=')?;
        (key.trim() == "folder_badges").then(|| value.trim().parse().ok())?
    })
}

/// Whether to badge git/Claude folders in `ls` output: on unless the config says otherwise.
fn load_folder_badges() -> bool {
    config_text().and_then(|t| parse_folder_badges(&t)).unwrap_or(true)
}

/// Remove native-only keys (`opacity`, `folder_badges`) so the file passes the strict
/// `sampa-config` parse (both `Config` and its sections `deny_unknown_fields`).
fn strip_native_keys(text: &str) -> String {
    text.lines()
        .filter(|l| {
            let l = l.split('#').next().unwrap_or("").trim_start();
            !["opacity", "folder_badges"].iter().any(|k| l.starts_with(k))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Background opacity from the config (clamped 0..1), defaulting to 1.0 (opaque).
fn load_opacity() -> f32 {
    config_text().and_then(|t| parse_opacity(&t)).unwrap_or(1.0).clamp(0.0, 1.0)
}

/// Set the window's app id / `WM_CLASS` (X11 and Wayland) so the desktop entry and its
/// icon bind to the window in launchers/taskbars. `class` is `sampa2` by default, or the
/// `--class` argument.
#[cfg(target_os = "linux")]
fn with_app_id(attrs: WindowAttributes, class: &str) -> WindowAttributes {
    use winit::platform::wayland::WindowAttributesExtWayland;
    use winit::platform::x11::WindowAttributesExtX11;
    let attrs = WindowAttributesExtX11::with_name(attrs, class, class);
    WindowAttributesExtWayland::with_name(attrs, class, class)
}
#[cfg(not(target_os = "linux"))]
fn with_app_id(attrs: WindowAttributes, _class: &str) -> WindowAttributes {
    attrs
}

/// Load config from the native XDG path if present, else built-in defaults (§11).
fn load_config() -> sampa_config::Config {
    if let Some(text) = config_text() {
        // Strip the native-only keys the strict sampa-config parse would reject.
        match sampa_config::Config::from_toml(&strip_native_keys(&text)) {
            Ok(c) => return c,
            Err(e) => eprintln!("config: {e}; using defaults"),
        }
    }
    sampa_config::Config::from_toml("").expect("built-in default config parses")
}

/// A cell's underline style (SGR `4` / `4:2` / `4:3` / `4:4` / `4:5`). nvim uses undercurl +
/// a colour for LSP diagnostics; the renderer draws each distinctly.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UnderlineKind {
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// The underline style a cell's flags encode; the specific styles win over plain `UNDERLINE`.
fn underline_kind(flags: Flags) -> UnderlineKind {
    if flags.contains(Flags::UNDERCURL) {
        UnderlineKind::Curly
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        UnderlineKind::Dotted
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        UnderlineKind::Dashed
    } else if flags.contains(Flags::DOUBLE_UNDERLINE) {
        UnderlineKind::Double
    } else if flags.contains(Flags::UNDERLINE) {
        UnderlineKind::Single
    } else {
        UnderlineKind::None
    }
}

/// A single displayable cell after VT-state + attribute resolution.
#[derive(Clone)]
struct CellVis {
    c: char,
    fg: [u8; 3],
    bg: [u8; 3],
    bold: bool,
    italic: bool,
    underline: UnderlineKind,
    underline_color: Option<[u8; 3]>, // SGR 58; None → draw in `fg`
    strike: bool,
    hyperlink: bool, // an OSC 8 link, bar `file:` ones (never openable, so not drawn as links)
    spacer: bool, // WIDE_CHAR_SPACER: the reserved right half of a wide char (no glyph of its own)
}

/// One frame's worth of grid content, extracted under the term lock.
struct Snapshot {
    cols: usize,
    rows: usize,
    offset: i32, // display_offset: image at absolute line L shows at row L + offset
    cells: Vec<CellVis>, // row-major, len == cols * rows
    cursor: Option<(usize, usize)>, // (row, col) for bar/underline cursors (block inverts the cell)
    cursor_rc: Option<(usize, usize)>, // (row, col) of the cursor for ANY style (IME preedit anchor)
    cursor_style: CursorStyle, // effective shape (DECSCUSR-or-config) — how the renderer draws it
    history: usize, // scrollback depth now — pairs with each image's base_history
    badges: Vec<(usize, usize, Badge)>, // (row, col) of each folder badge; see `folder_badges`
}

impl Snapshot {
    fn cell(&self, r: usize, c: usize) -> &CellVis {
        &self.cells[r * self.cols + c]
    }
    fn to_text(&self) -> String {
        let mut s = String::with_capacity(self.rows * (self.cols + 1));
        for r in 0..self.rows {
            for c in 0..self.cols {
                s.push(self.cell(r, c).c);
            }
            s.push('\n');
        }
        s
    }
}

/// What the renderer needs to draw the command-palette dropdown: the query, the
/// currently-visible rows, and which of those rows is selected.
struct PaletteView<'a> {
    query: &'a str,
    rows: &'a [PaletteMatch],
    selected: usize,
}

/// One colored run of overlay body text: `(text, rgb, bold, italic)`.
type BodySpan = (String, [u8; 3], bool, bool);

/// A bottom overlay panel (man page or command preview): a header line and the visible
/// body (already sliced to what fits, lines joined by `\n`).
struct PanelView<'a> {
    title: &'a str,
    body: &'a str,
    /// Optional per-span colors for the body (the AI overlay highlights its command).
    /// When `None`, the body renders in a single foreground color. When `Some`, the
    /// spans replace it — their concatenated text should match `body` so the panel
    /// height (computed from `body`'s line count) still lines up.
    body_spans: Option<&'a [BodySpan]>,
}

/// What the `ps` enhancement panel is showing: the decorated table, or a one-line reason
/// it isn't (config `off`, terminal too narrow, or no `ps aux` block in the buffer).
enum PsView {
    Table(Box<Quiet>),
    Message(String),
}

/// Live sort order for the ps panel (spec §5, level 1b). `Order` keeps the printed `ps`
/// sequence; `c`/`m`/`p` switch to CPU/MEM descending or PID ascending.
#[derive(Clone, Copy, PartialEq)]
enum PsSort {
    Order,
    Cpu,
    Mem,
    Pid,
}

impl PsSort {
    fn label(self) -> &'static str {
        match self {
            PsSort::Order => "ps order",
            PsSort::Cpu => "cpu↓",
            PsSort::Mem => "mem↓",
            PsSort::Pid => "pid↑",
        }
    }
}

/// One rendered line of the 1c grouped inspector (spec §6): a group header, or a member
/// row (carrying its group index so `←` can collapse the row's parent).
#[derive(Clone, Copy)]
enum PsVLine {
    Header(usize),    // index into `ps_groups`
    Row(usize, usize), // (group index, row index into the Quiet)
}

/// One visible row of the `cd` directory tree picker (spec-cd-tree-picker.md): a
/// subdirectory at a given indent depth, and whether it's currently expanded. Collapsed
/// subtrees are removed from the flat list, so the vector *is* the visible row list.
struct CdNode {
    dir: Dir,
    depth: usize,
    expanded: bool,
}

/// One laid-out cell of the `du` disk-usage treemap (spec-du-treemap.md §4): a pixel
/// rectangle sized so its area is proportional to `size_kb`. `child` indexes the current
/// view node's children (`None` = the "(files here)" remainder box, which isn't zoomable).
#[derive(Clone)]
struct DuBox {
    rect: [f32; 4], // x, y, w, h in physical pixels
    name: String,
    /// Full path, for the readout strip and the `cd` `Enter` composes. The remainder box
    /// carries the view node's own path, as the rings' remainder sector does — it stands
    /// for that directory's own files, so there is nowhere else for it to point.
    path: String,
    size_kb: u64,
    child: Option<usize>,
}

/// Format a `du -k` size (KiB) as a human string: `K`/`M`/`G`/`T`, one decimal.
fn fmt_kib(kb: u64) -> String {
    const M: f64 = 1024.0;
    const G: f64 = 1024.0 * 1024.0;
    const T: f64 = 1024.0 * 1024.0 * 1024.0;
    let k = kb as f64;
    if k >= T {
        format!("{:.1}T", k / T)
    } else if k >= G {
        format!("{:.1}G", k / G)
    } else if k >= M {
        format!("{:.1}M", k / M)
    } else {
        format!("{kb}K")
    }
}

/// Treemap box fill colours (spec-du-treemap.md §4) — cycled by index; harmonious but
/// distinct so adjacent boxes read apart.
const DU_PALETTE: &[[u8; 3]] = &[
    [0x5b, 0x8a, 0xa6], [0x8a, 0xa6, 0x5b], [0xc0, 0x9b, 0x54], [0xa6, 0x5b, 0x8a],
    [0x5b, 0xa6, 0x93], [0xa6, 0x7d, 0x5b], [0x7d, 0x5b, 0xa6], [0x5b, 0x6f, 0xa6],
];

/// A **backstop** on a `du` scan, not the thing standing between the user and a view.
///
/// Until 0.15.2 this was the real limit on what the disk-usage view could show, because the
/// scan was all-or-nothing: 6 s showed nothing on a real `$HOME`, and 90 s was chosen from a
/// single measurement of 67 s. That measurement then went stale in a day — the same home
/// directory measured **91.1 s** while this change was being written, i.e. the shipped
/// budget had already become a coin toss.
///
/// The premise under all of that was wrong. `du` does **not** print only at the end; it
/// prints each directory as it finishes it, so the output arrives steadily:
///
/// ```text
/// du -k -x --max-depth=4 /home/<user>   10 924 lines over 91.1 s
///   by  9.1s   1 208 lines (11%)
///   by 45.5s   5 533 lines (51%)
///   by 91.1s  10 924 lines (100%)
/// ```
///
/// The view is therefore built from the rows as they land ([`DuBuild`]) and redrawn every
/// [`DU_PROGRESS_MS`], so there is something on screen about a second in. What remains here
/// only stops a scan that has gone truly unbounded — a `du` wedged on a dead mount — and at
/// ten minutes it is far outside any scan a user is still waiting on. Whatever has arrived
/// by then is kept and the strip says the view is partial.
///
/// `df`'s own 6 s is a different thing — a stale mount, where waiting longer helps nobody —
/// and is deliberately left alone.
const DU_TIMEOUT_SECS: u64 = 600;

/// How often a running scan hands the UI the tree it has so far. Four times a second is
/// fast enough to read as filling in, and slow enough that the relayout is not the work.
const DU_PROGRESS_MS: u64 = 250;

/// Builds a [`DuNode`] tree from `du` rows **as they arrive**.
///
/// `sampa_dumap::parse_du` cannot do this: it infers the root from the rows, taking the
/// largest entry whose parent is absent. Mid-scan that is some directory four levels down,
/// because `du` prints children before parents — so a partial parse is rooted in the wrong
/// place and reshuffles wildly as rows land. Here the root is known up front (it is the cwd
/// being scanned) and never moves.
///
/// Linkage is kept separately from sizes for the same reason. A row for `a/b/c` links `c`
/// to `b` and `b` to `a` **immediately**, before either ancestor's own row exists, so a
/// subtree is visible while it is still being walked rather than appearing whole at the end.
/// A directory whose own row has not arrived is sized by the children that have, which is a
/// lower bound that only rises; when its row lands, the true size (which includes the files
/// sitting directly in it) replaces the sum.
struct DuBuild {
    root: String,
    size: std::collections::HashMap<String, u64>,
    kids: std::collections::HashMap<String, Vec<String>>,
    linked: std::collections::HashSet<String>,
}

impl DuBuild {
    fn new(root: &str) -> Self {
        Self {
            root: du_norm(root),
            size: std::collections::HashMap::new(),
            kids: std::collections::HashMap::new(),
            linked: std::collections::HashSet::new(),
        }
    }

    /// Record one `<size>\t<path>` row. `false` for a malformed line (the caller controls
    /// the format, so this is defensive); blank lines are fine and ignored.
    fn push_line(&mut self, line: &str) -> bool {
        let line = line.trim_end().trim_end_matches('\r');
        if line.trim().is_empty() {
            return true;
        }
        let Some((s, p)) = line.split_once('\t') else { return false };
        let Ok(kb) = s.trim().parse::<u64>() else { return false };
        let path = du_norm(p);
        if path.is_empty() {
            return true;
        }
        self.link(&path);
        self.size.insert(path, kb);
        true
    }

    /// Link `path` to the root through every ancestor between them, creating the ancestors
    /// as nodes if their own rows have not arrived. Stops at the first already-linked
    /// ancestor, since everything above it is linked too. A path outside the root is
    /// ignored rather than walked past `/`.
    fn link(&mut self, path: &str) {
        if path == self.root {
            return;
        }
        if !path.starts_with(&self.root) || !path[self.root.len()..].starts_with('/') {
            return;
        }
        let mut cur = path.to_string();
        while cur != self.root {
            let Some(par) = du_parent(&cur) else { return };
            if !self.linked.insert(cur.clone()) {
                return;
            }
            self.kids.entry(par.clone()).or_default().push(cur);
            cur = par;
        }
    }

    /// How many directories have been seen — rows parsed, not nodes linked.
    fn dirs(&self) -> usize {
        self.size.len()
    }

    /// The tree so far, or `None` before anything under the root has arrived.
    fn tree(&self) -> Option<DuNode> {
        if self.size.is_empty() {
            return None;
        }
        Some(self.build(&self.root))
    }

    fn build(&self, path: &str) -> DuNode {
        let mut children: Vec<DuNode> = self
            .kids
            .get(path)
            .map(|k| k.iter().map(|c| self.build(c)).collect())
            .unwrap_or_default();
        children.sort_by(|a, b| b.size_kb.cmp(&a.size_kb).then_with(|| a.name.cmp(&b.name)));
        let sum: u64 = children.iter().map(|c| c.size_kb).sum();
        DuNode {
            name: du_base(path),
            path: path.to_string(),
            // A parent's own row is authoritative once it lands; `max` only guards against
            // a row that contradicts its children (it cannot, but the tree must stay sane).
            size_kb: self.size.get(path).copied().unwrap_or(sum).max(sum),
            children,
        }
    }
}

/// Trim a single trailing slash (keeping root `/`) and surrounding whitespace — the same
/// normalization `sampa_dumap::parse_du` applies, so the two agree on what a path is.
fn du_norm(p: &str) -> String {
    let p = p.trim();
    if p.len() > 1 { p.trim_end_matches('/').to_string() } else { p.to_string() }
}

/// The parent path, or `None` at a top-level entry.
fn du_parent(p: &str) -> Option<String> {
    match p.rsplit_once('/') {
        Some(("", _)) | None => None,
        Some((par, _)) => Some(par.to_string()),
    }
}

/// The last path component (the directory's own name).
fn du_base(p: &str) -> String {
    match p.rsplit_once('/') {
        Some((_, name)) if !name.is_empty() => name.to_string(),
        _ => p.to_string(),
    }
}

/// Run a **read-only** `du -k -x --max-depth=4 <cwd>` and stream what it prints into the
/// overlay (spec-du-treemap.md §3), posting the tree so far every [`DU_PROGRESS_MS`].
///
/// Runs on its own thread and owns the child process. It stops early in three ways:
/// superseded (`shared_gen` moved on — the overlay closed or re-scanned, so the child is
/// killed rather than left walking a 142 GB home for nothing), [`DU_TIMEOUT_SECS`] reached,
/// or `du` finishing. Only the last is the ordinary case.
///
/// A separate reader thread owns the pipe, so the budget is enforced even if `du` stops
/// printing entirely: this loop is always in `recv_timeout`, never blocked on a read.
fn stream_du(
    cwd: &str,
    gen: u64,
    shared_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    proxy: winit::event_loop::EventLoopProxy<UserEvent>,
) {
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::{Duration, Instant};

    let fail = |msg: String| {
        let _ = proxy.send_event(UserEvent::DuReady { gen, result: Err(msg) });
    };
    let mut child = match std::process::Command::new("du")
        .args(["-k", "-x", "--max-depth=4", cwd])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return fail(format!("du couldn't start: {e}")),
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        return fail("du produced no output pipe.".to_string());
    };

    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut build = DuBuild::new(cwd);
    let interval = Duration::from_millis(DU_PROGRESS_MS);
    let deadline = Instant::now() + Duration::from_secs(DU_TIMEOUT_SECS);
    let mut next_push = Instant::now() + interval;
    let superseded =
        |g: &std::sync::Arc<std::sync::atomic::AtomicU64>| g.load(std::sync::atomic::Ordering::SeqCst) != gen;

    loop {
        if superseded(&shared_gen) {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let note = format!("stopped after {}m — this directory is still being walked", DU_TIMEOUT_SECS / 60);
            return match build.tree() {
                Some(tree) => {
                    let dirs = build.dirs();
                    let _ = proxy.send_event(UserEvent::DuTruncated { gen, tree, dirs, note });
                }
                None => fail(note),
            };
        }
        let wait = next_push.saturating_duration_since(now).min(deadline - now);
        match rx.recv_timeout(wait) {
            Ok(line) => {
                build.push_line(&line);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // Checked on every pass, not only on the timeout arm: while rows are flowing the
        // channel is never empty, so a timeout-only push would never fire.
        if Instant::now() >= next_push {
            next_push = Instant::now() + interval;
            if let Some(tree) = build.tree() {
                let dirs = build.dirs();
                let _ = proxy.send_event(UserEvent::DuProgress { gen, tree, dirs });
            }
        }
    }

    let _ = child.wait();
    match build.tree() {
        Some(tree) => {
            let _ = proxy.send_event(UserEvent::DuReady { gen, result: Ok(tree) });
        }
        None => fail("Nothing to show (empty or unreadable directory).".to_string()),
    }
}

/// Truncate `s` to at most `n` chars, keeping the **tail** (mount paths read from the right)
/// behind a leading ellipsis when clipped.
fn trunc_tail(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        return s.to_string();
    }
    let tail: String = chars[chars.len() - (n.saturating_sub(1))..].iter().collect();
    format!("…{tail}")
}

/// Summarize an OSC-52 clipboard payload for the consent modal: a byte-count label and a
/// single-line preview with control characters neutralized and the text clipped to 60 chars
/// (a trailing `…` marks a clip or a multi-line payload). Never renders raw control bytes.
fn osc52_preview(text: &str) -> (String, String) {
    let bytes = text.len();
    let label = format!("{bytes} byte{}", if bytes == 1 { "" } else { "s" });
    let first = text.lines().next().unwrap_or("");
    let clean: String = first
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let clipped = clean.chars().count() > 60 || text.lines().nth(1).is_some();
    let head: String = clean.chars().take(60).collect();
    let preview = format!("\u{201c}{head}{}\u{201d}", if clipped { "…" } else { "" });
    (label, preview)
}

/// Whether a paste should raise the multi-line confirm modal (§13 paste safety). Only when the
/// app is **not** in bracketed-paste mode — a bracketed-paste-aware program (shell/editor) is
/// told "this is pasted", so it won't auto-run the lines — **and** the text is genuinely
/// multi-line: trailing newlines are ignored (a single command with a trailing `\n` just runs
/// the one line the user meant), but an *interior* newline would submit a command before the
/// user can review it. Pure, so the gate is unit-tested.
fn paste_needs_confirm(text: &str, bracketed: bool) -> bool {
    !bracketed && text.trim_end_matches(['\n', '\r']).contains('\n')
}

/// Line count and a short, control-safe preview for the multi-line paste modal: the first two
/// non-empty logical lines, each clipped to 60 chars, with a trailing `…` when more follows.
fn paste_preview(text: &str) -> (usize, String) {
    let lines: Vec<&str> = text.trim_end_matches(['\n', '\r']).split('\n').collect();
    let n = lines.len();
    let clip = |s: &str| -> String {
        let clean: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        let head: String = clean.chars().take(60).collect();
        format!("{head}{}", if clean.chars().count() > 60 { "…" } else { "" })
    };
    let mut preview = lines.iter().take(2).map(|l| clip(l)).collect::<Vec<_>>().join("\n");
    if n > 2 {
        preview.push_str(&format!("\n… (+{} more line{})", n - 2, if n - 2 == 1 { "" } else { "s" }));
    }
    (n, preview)
}

/// Run a **read-only, timeout-bounded** `df -k` off the caller's thread and parse it into
/// per-filesystem usage rows (spec-df-gauge.md §3). `df` stats every mount and can block on a
/// stale network mount, so a reader thread drains stdout and the child is killed at 6s.
fn run_df() -> Result<Vec<FsUsage>, String> {
    use std::io::Read;
    let mut child = std::process::Command::new("df")
        .arg("-k")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("df couldn't start: {e}"))?;
    let stdout = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut o) = stdout {
            let _ = o.read_to_string(&mut s);
        }
        let _ = tx.send(s);
    });
    match rx.recv_timeout(std::time::Duration::from_secs(6)) {
        Ok(text) => {
            let _ = child.wait();
            parse_df(&text)
                .filter(|rows| !rows.is_empty())
                .ok_or_else(|| "df produced no readable filesystems.".to_string())
        }
        Err(_) => {
            let _ = child.kill();
            Err("df timed out after 6s — a mount may be stale.".to_string())
        }
    }
}

/// Run a **bounded, read-only** `ping -c 20 -i 0.2 -w 8 <host>` off the caller's thread and
/// parse it into a report (spec-ping-chart.md §3). `host` is a lone argv (no shell); a reader
/// thread drains stdout and the child is killed at a 12s backstop.
fn run_ping(host: &str) -> Result<PingReport, String> {
    use std::io::Read;
    let mut child = std::process::Command::new("ping")
        .args(["-c", "20", "-i", "0.2", "-w", "8", host])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("ping couldn't start: {e}"))?;
    let stdout = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut o) = stdout {
            let _ = o.read_to_string(&mut s);
        }
        let _ = tx.send(s);
    });
    match rx.recv_timeout(std::time::Duration::from_secs(12)) {
        Ok(text) => {
            let _ = child.wait();
            parse_ping(&text).ok_or_else(|| "ping produced no parseable replies.".to_string())
        }
        Err(_) => {
            let _ = child.kill();
            Err("ping timed out — the host may be unreachable.".to_string())
        }
    }
}

/// Squarified treemap layout (Bruls, Huizing & van Wijk): lay `weights` (descending) into
/// `rect` [x,y,w,h] so each area ∝ weight and boxes stay near square. Returns one rect per
/// weight, in input order.
fn squarify(weights: &[u64], rect: [f32; 4]) -> Vec<[f32; 4]> {
    let n = weights.len();
    let mut out = vec![[rect[0], rect[1], 0.0, 0.0]; n];
    let total: u64 = weights.iter().sum();
    if total == 0 || n == 0 {
        return out;
    }
    let full_area = (rect[2] as f64) * (rect[3] as f64);
    // Each weight's target pixel area.
    let areas: Vec<f64> = weights.iter().map(|&w| w as f64 / total as f64 * full_area).collect();

    // "Worst" aspect ratio of a row of `areas` laid along a strip of side `side`.
    let worst = |row: &[(usize, f64)], side: f64| -> f64 {
        if row.is_empty() || side <= 0.0 {
            return f64::INFINITY;
        }
        let s: f64 = row.iter().map(|&(_, a)| a).sum();
        let (mn, mx) = row.iter().fold((f64::INFINITY, 0.0_f64), |(mn, mx), &(_, a)| {
            (mn.min(a), mx.max(a))
        });
        let s2 = s * s;
        let side2 = side * side;
        (side2 * mx / s2).max(s2 / (side2 * mn))
    };

    let (mut x, mut y, mut w, mut h) = (rect[0] as f64, rect[1] as f64, rect[2] as f64, rect[3] as f64);
    let mut i = 0;
    let mut row: Vec<(usize, f64)> = Vec::new();
    while i < n {
        let side = w.min(h);
        let cand = areas[i];
        let with = {
            let mut r = row.clone();
            r.push((i, cand));
            worst(&r, side)
        };
        if row.is_empty() || with <= worst(&row, side) {
            row.push((i, cand));
            i += 1;
        } else {
            // Commit the row along the shorter side, then shrink the free rect.
            let row_sum: f64 = row.iter().map(|&(_, a)| a).sum();
            if w <= h {
                let rh = row_sum / w; // row occupies full width, this height
                let mut cx = x;
                for &(idx, a) in &row {
                    let cw = a / rh;
                    out[idx] = [cx as f32, y as f32, cw as f32, rh as f32];
                    cx += cw;
                }
                y += rh;
                h -= rh;
            } else {
                let rw = row_sum / h;
                let mut cy = y;
                for &(idx, a) in &row {
                    let ch = a / rw;
                    out[idx] = [x as f32, cy as f32, rw as f32, ch as f32];
                    cy += ch;
                }
                x += rw;
                w -= rw;
            }
            row.clear();
        }
    }
    // Flush the final row.
    if !row.is_empty() {
        let row_sum: f64 = row.iter().map(|&(_, a)| a).sum();
        if w <= h {
            let rh = if w > 0.0 { row_sum / w } else { 0.0 };
            let mut cx = x;
            for &(idx, a) in &row {
                let cw = if rh > 0.0 { a / rh } else { 0.0 };
                out[idx] = [cx as f32, y as f32, cw as f32, rh as f32];
                cx += cw;
            }
        } else {
            let rw = if h > 0.0 { row_sum / h } else { 0.0 };
            let mut cy = y;
            for &(idx, a) in &row {
                let ch = if rw > 0.0 { a / rw } else { 0.0 };
                out[idx] = [x as f32, cy as f32, rw as f32, ch as f32];
                cy += ch;
            }
        }
    }
    out
}

/// Which way a keyboard step moves across the treemap (spec-du-treemap.md §5).
///
/// Deliberately not [`DuStep`]: the rings have a ring axis and a depth axis, so their four
/// keys mean *anticlockwise / clockwise / shallower / deeper*. The treemap shows one level
/// tiling a rectangle, where the same four keys mean nothing but the four directions on
/// screen. Sharing one enum between them would make either set of variant names a lie.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DuDir {
    Left,
    Right,
    Up,
    Down,
}

/// Move the keyboard focus one cell across a laid-out treemap, returning the cell to focus
/// next.
///
/// Like [`arc_step`], the layout is the only state this needs, so a relayout mid-scan
/// cannot leave the focus describing a tiling that is no longer there.
///
/// A squarified treemap is a tiling, not a grid: rows run full-width or full-height but a
/// row's cells are of unequal extent, so "the cell to the right" is not a column index.
/// Candidates are the cells whose centre lies in the direction of travel, ranked by
/// whether the cell overlaps this one on the axis *across* the travel, then by distance
/// along the travel, then by offset across it.
///
/// That first key is what keeps a step along a row from leaving the row: a cell sharing an edge
/// with this one is the one the eye calls its neighbour, even when a cell in the next row
/// over happens to have a nearer centre. The last key only breaks ties, so no step is
/// ambiguous.
///
/// `None` means there is nowhere to go — the edge of the map in that direction. Unlike a
/// ring there is nothing circular to wrap around, so the caller leaves the focus where it
/// is rather than wrapping to the far side of the rectangle.
fn rect_step(boxes: &[DuBox], from: Option<usize>, dir: DuDir) -> Option<usize> {
    // Cells too thin to draw (the renderer skips them at the same threshold) are not
    // destinations either: arrowing onto one would mark something invisible.
    let live = |b: &DuBox| b.rect[2] >= 1.5 && b.rect[3] >= 1.5;
    let Some(i) = from else {
        // Nothing focused yet: the first drawable cell, which is the largest — `squarify`
        // is fed the children largest-first.
        return boxes.iter().position(live);
    };
    let cur = boxes.get(i)?;
    let mid = |b: &DuBox| [b.rect[0] + 0.5 * b.rect[2], b.rect[1] + 0.5 * b.rect[3]];
    let [cx, cy] = mid(cur);
    // (along, across): distance in the direction of travel, and the perpendicular offset.
    let project = |b: &DuBox| {
        let [x, y] = mid(b);
        match dir {
            DuDir::Left => (cx - x, (y - cy).abs()),
            DuDir::Right => (x - cx, (y - cy).abs()),
            DuDir::Up => (cy - y, (x - cx).abs()),
            DuDir::Down => (y - cy, (x - cx).abs()),
        }
    };
    let overlaps = |b: &DuBox| match dir {
        DuDir::Left | DuDir::Right => {
            b.rect[1] < cur.rect[1] + cur.rect[3] && cur.rect[1] < b.rect[1] + b.rect[3]
        }
        DuDir::Up | DuDir::Down => {
            b.rect[0] < cur.rect[0] + cur.rect[2] && cur.rect[0] < b.rect[0] + b.rect[2]
        }
    };
    (0..boxes.len())
        // Half a pixel of slack, not zero: a cell stacked squarely above or below this one
        // shares its horizontal centre, and must not count as being to the side of it.
        .filter(|&j| j != i && live(&boxes[j]) && project(&boxes[j]).0 > 0.5)
        .min_by(|&a, &b| {
            let (aa, ac) = project(&boxes[a]);
            let (ba, bc) = project(&boxes[b]);
            // `true` sorts first, hence b against a on the first key.
            overlaps(&boxes[b])
                .cmp(&overlaps(&boxes[a]))
                .then(aa.total_cmp(&ba))
                .then(ac.total_cmp(&bc))
        })
}

/// What a marked treemap cell *is*, so the mark can be found again after a relayout —
/// the counterpart of [`arc_mark_id`], and needed for the same reason: the boxes are
/// rebuilt by every resize and four times a second while the scan runs, and the index
/// that named `.config` one frame names `Documents` the next.
///
/// A name is enough here where the rings need a path, because one treemap holds a single
/// level, within which names are unique. The flag separates the `(files here)` remainder
/// from a real child, as it does for the rings — the remainder carries the view's own
/// path, so the path alone would not tell them apart.
fn box_mark_id(boxes: &[DuBox], at: Option<usize>) -> Option<(String, bool)> {
    at.and_then(|i| boxes.get(i)).map(|b| (b.name.clone(), b.child.is_none()))
}

fn box_mark_find(boxes: &[DuBox], id: Option<(String, bool)>) -> Option<usize> {
    let (name, remainder) = id?;
    boxes.iter().position(|b| b.name == name && b.child.is_none() == remainder)
}

/// One laid-out ring segment of the `du` sunburst (spec-du-rings.md §4): an annulus sector
/// centred on the hub, its angular span ∝ `size_kb` and its radius band set by its depth.
/// Angles are radians from 12 o'clock, increasing clockwise — the convention `ARC_SHADER`
/// and [`arc_hit`] both measure in, so the pointer picks what the eye sees.
#[derive(Clone)]
struct DuArc {
    center: [f32; 2],
    r0: f32, // inner / outer radius in physical pixels
    r1: f32,
    a0: f32, // start / end angle, radians clockwise from 12 o'clock
    a1: f32,
    name: String,
    path: String,
    size_kb: u64,
    /// Child-index path from the current view node, so a click descends to any ring in one
    /// step. `None` for the `(files here)` remainder — there is no directory to go into.
    zoom: Option<Vec<usize>>,
    /// Branch tint, lightened a step per depth. `None` for the remainder, which the
    /// renderer fills from the theme like the treemap's muted box.
    color: Option<[u8; 3]>,
}

/// How many scanned levels the rings show. The `du` scan is `--max-depth=4`, so this draws
/// everything it collected; deeper nodes don't exist to lay out.
const DU_RING_DEPTH: usize = 4;
/// The thinnest sector worth an instance (radians, ~0.7°). Below this a segment is barely a
/// pixel at the outer ring, so it and its subtree are dropped rather than inflating the
/// instance count with invisible geometry.
const DU_MIN_SWEEP: f32 = 0.012;

/// Sunburst (polar treemap) layout for the `du` rings view: walk `view`'s subtree and emit
/// one annulus sector per descendant, each child's angular span proportional to its share
/// of its parent's size. Where the squarified treemap shows one level and makes you zoom,
/// this puts every scanned depth on screen at once — the same `DuNode` tree, read radially.
///
/// `hub` is the radius of the empty centre (which carries the view node's own label),
/// `ring` the thickness of one depth band, and `levels` how many bands to emit. Returns
/// sectors in tree order.
fn sunburst(view: &DuNode, center: [f32; 2], hub: f32, ring: f32, levels: usize) -> Vec<DuArc> {
    let mut out = Vec::new();
    let mut zoom = Vec::new();
    push_ring(view, center, hub, ring, levels, 0, 0.0, std::f32::consts::TAU, &mut zoom, None, &mut out);
    out
}

/// How many levels of children `node` has, capped at `cap`. The rings divide their radius
/// by this rather than by [`DU_RING_DEPTH`], so a view only one level deep gets one
/// full-thickness band instead of a thin ring adrift in a circle sized for a tree that
/// isn't there — which is what zooming to the bottom of the scan leaves you with.
fn subtree_depth(node: &DuNode, cap: usize) -> usize {
    if cap == 0 || node.children.is_empty() {
        return 0;
    }
    1 + node.children.iter().map(|c| subtree_depth(c, cap - 1)).max().unwrap_or(0)
}

/// One level of [`sunburst`]: lay `node`'s children across `sweep` radians starting at
/// `a0`, then recurse into each. `tint` is the top-level ancestor's palette colour,
/// inherited down the branch so a whole subtree reads as one family.
#[allow(clippy::too_many_arguments)]
fn push_ring(
    node: &DuNode,
    center: [f32; 2],
    hub: f32,
    ring: f32,
    levels: usize,
    depth: usize,
    a0: f32,
    sweep: f32,
    zoom: &mut Vec<usize>,
    tint: Option<[u8; 3]>,
    out: &mut Vec<DuArc>,
) {
    if depth >= levels || node.size_kb == 0 || sweep < DU_MIN_SWEEP {
        return;
    }
    let (r0, r1) = (hub + depth as f32 * ring, hub + (depth + 1) as f32 * ring);
    let mut a = a0;
    for (i, child) in node.children.iter().enumerate() {
        let span = sweep * (child.size_kb as f32 / node.size_kb as f32);
        if span < DU_MIN_SWEEP {
            a += span;
            continue;
        }
        // Depth 0 seeds the branch colour from the palette; deeper rings inherit it.
        let branch = tint.unwrap_or(DU_PALETTE[i % DU_PALETTE.len()]);
        zoom.push(i);
        out.push(DuArc {
            center,
            r0,
            r1,
            a0: a,
            a1: a + span,
            name: child.name.clone(),
            path: child.path.clone(),
            size_kb: child.size_kb,
            zoom: Some(zoom.clone()),
            color: Some(blend(branch, [0xff, 0xff, 0xff], depth as f32 * 0.11)),
        });
        push_ring(child, center, hub, ring, levels, depth + 1, a, span, zoom, Some(branch), out);
        zoom.pop();
        a += span;
    }
    // The bytes in `node` itself (its size minus its children's) close the ring, so each
    // level's sectors sum to its parent's sweep — the radial form of the treemap's
    // `(files here)` box. Not zoomable: there is no child directory behind it.
    let child_sum: u64 = node.children.iter().map(|c| c.size_kb).sum();
    let remainder = node.size_kb.saturating_sub(child_sum);
    if remainder > 0 && !node.children.is_empty() {
        let span = sweep * (remainder as f32 / node.size_kb as f32);
        if span >= DU_MIN_SWEEP {
            out.push(DuArc {
                center,
                r0,
                r1,
                a0: a,
                a1: a + span,
                name: "(files here)".to_string(),
                path: node.path.clone(),
                size_kb: remainder,
                zoom: None,
                color: None,
            });
        }
    }
}

/// The radius and angle of `(x, y)` about `center` — angle from 12 o'clock, clockwise, in
/// `[0, TAU)`. Mirrors `ARC_SHADER`'s fragment math so hit-testing agrees with the pixels.
fn polar(center: [f32; 2], x: f32, y: f32) -> (f32, f32) {
    let (dx, dy) = (x - center[0], y - center[1]);
    let mut ang = dx.atan2(-dy);
    if ang < 0.0 {
        ang += std::f32::consts::TAU;
    }
    (dx.hypot(dy), ang)
}

/// Does `(x, y)` fall inside `arc`? The epsilon keeps the hairline where a level's sectors
/// meet (and the seam at 12 o'clock, where accumulated spans land a hair short of `TAU`)
/// from reading as a gap the pointer can fall through.
fn arc_hit(arc: &DuArc, x: f32, y: f32) -> bool {
    let (r, ang) = polar(arc.center, x, y);
    r >= arc.r0 && r <= arc.r1 && ang >= arc.a0 - 1e-3 && ang <= arc.a1 + 1e-3
}

/// A sector's label anchor and the room it has: the centroid (mid radius, mid angle), an
/// estimate of the width available there, and the ring thickness. Labels are horizontal —
/// glyphon 0.12 has no per-text-area transform, so they cannot follow the ring's curve.
///
/// The width is the chord at the mid radius, which is an **estimate and not a bound**: a
/// horizontal line through a sector facing east runs radially, where the room is the band
/// thickness and not the chord at all. It is kept because it reads well in practice at the
/// angles where sectors are actually labelled, and because the drawn box is capped at
/// 220 px regardless.
///
/// The sweep is clamped to half a turn first, and that part *is* load-bearing.
/// `sin(sweep/2)` peaks at a half turn and falls back to **zero** at a full one, so an
/// unclamped chord rejects exactly the sectors with the most room: a directory holding one
/// dominant child drew that child unlabelled while labelling its own smaller children —
/// seen on `~/Documents`, where `GitHub` is 34.2 G of 34.2 G and swept the whole dial.
/// Clamped, the width rises with the sweep and then holds at the diameter `2·rm`, so no
/// sector can be labelled less generously than a narrower one in the same band.
fn arc_label_box(arc: &DuArc) -> ([f32; 2], f32, f32) {
    let rm = 0.5 * (arc.r0 + arc.r1);
    let am = 0.5 * (arc.a0 + arc.a1);
    let pos = [arc.center[0] + rm * am.sin(), arc.center[1] - rm * am.cos()];
    let sweep = (arc.a1 - arc.a0).min(std::f32::consts::PI);
    (pos, 2.0 * rm * (0.5 * sweep).sin(), arc.r1 - arc.r0)
}

/// What a marker index is pointing at, in terms that survive a relayout: the sector's own
/// path, plus whether it is the `(files here)` remainder — which shares its parent's path
/// and so would otherwise be indistinguishable from it.
fn arc_mark_id(arcs: &[DuArc], at: Option<usize>) -> Option<(String, bool)> {
    at.and_then(|i| arcs.get(i)).map(|a| (a.path.clone(), a.zoom.is_none()))
}

/// Find that sector again in a freshly laid-out set. `None` when it is no longer on screen
/// — a zoom moved the view, say — which drops the marker, as it should.
fn arc_mark_find(arcs: &[DuArc], id: Option<(String, bool)>) -> Option<usize> {
    let (path, remainder) = id?;
    arcs.iter().position(|a| a.path == path && a.zoom.is_none() == remainder)
}

/// Which way a keyboard step moves through the rings (spec-du-rings.md §5).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DuStep {
    /// Anticlockwise along the current ring, wrapping at 12 o'clock.
    Prev,
    /// Clockwise along the current ring, wrapping at 12 o'clock.
    Next,
    /// One ring inward, toward the hub — shallower in the tree.
    In,
    /// One ring outward — deeper in the tree, following the focused sector's own angle.
    Out,
}

/// Move the keyboard focus one step through a laid-out sunburst, returning the sector to
/// focus next.
///
/// The layout is the only state this needs: a ring is the set of sectors sharing an `r0`,
/// and the sectors of one ring tile its parent's sweep exactly, so "the child under this
/// one" is simply the sector in the next ring out whose sweep contains the current
/// sector's mid-angle. Nothing is stored between steps, so a relayout mid-scan cannot
/// leave the focus describing a tree that is no longer there.
///
/// `None` means there is nowhere to go: at the outermost ring (nothing deeper to enter) or
/// at the innermost one going in (the hub is not a sector). The caller distinguishes the
/// two — going in from the innermost ring clears the focus, while a step with no target
/// leaves it alone rather than dropping it.
fn arc_step(arcs: &[DuArc], from: Option<usize>, step: DuStep) -> Option<usize> {
    if arcs.is_empty() {
        return None;
    }
    // Rings compared by `r0` with a half-pixel slack: the band radii are computed per
    // sector from the same float arithmetic, so they are equal in intent, not in bits.
    let same_ring = |a: f32, b: f32| (a - b).abs() < 0.5;
    let Some(i) = from else {
        // Nothing focused yet: the largest sector of the innermost ring, which is the
        // first one `sunburst` emits.
        let inner = arcs.iter().map(|a| a.r0).fold(f32::INFINITY, f32::min);
        return arcs.iter().position(|a| same_ring(a.r0, inner));
    };
    let cur = arcs.get(i)?;
    match step {
        DuStep::Prev | DuStep::Next => {
            let mut ring: Vec<usize> =
                (0..arcs.len()).filter(|&j| same_ring(arcs[j].r0, cur.r0)).collect();
            ring.sort_by(|&x, &y| arcs[x].a0.total_cmp(&arcs[y].a0));
            let at = ring.iter().position(|&j| j == i)?;
            let n = ring.len();
            // Wrapping is the right end-stop here: a ring is a circle, and stopping at
            // 12 o'clock would strand the sector either side of the seam.
            let to = if step == DuStep::Next { (at + 1) % n } else { (at + n - 1) % n };
            Some(ring[to])
        }
        DuStep::In | DuStep::Out => {
            let mut radii: Vec<f32> = arcs.iter().map(|a| a.r0).collect();
            radii.sort_by(f32::total_cmp);
            radii.dedup_by(|a, b| same_ring(*a, *b));
            let at = radii.iter().position(|r| same_ring(*r, cur.r0))?;
            let want = match step {
                DuStep::Out => *radii.get(at + 1)?,
                _ => *radii.get(at.checked_sub(1)?)?,
            };
            let mid = 0.5 * (cur.a0 + cur.a1);
            // The same epsilon `arc_hit` uses, for the same reason: accumulated sweeps
            // leave hairline gaps where sectors meet.
            arcs.iter().position(|a| {
                same_ring(a.r0, want) && a.a0 - 1e-3 <= mid && mid <= a.a1 + 1e-3
            })
        }
    }
}

/// Tight pixel bounding box of an annulus sector, used as the instance's quad so the
/// fragment shader only runs where the sector can be. Padded a pixel for the edge AA.
fn arc_bbox(arc: &DuArc) -> [f32; 4] {
    use std::f32::consts::FRAC_PI_2;
    let pt = |r: f32, a: f32| [arc.center[0] + r * a.sin(), arc.center[1] - r * a.cos()];
    let mut xs = [f32::INFINITY, f32::NEG_INFINITY];
    let mut ys = [f32::INFINITY, f32::NEG_INFINITY];
    let mut add = |p: [f32; 2]| {
        xs = [xs[0].min(p[0]), xs[1].max(p[0])];
        ys = [ys[0].min(p[1]), ys[1].max(p[1])];
    };
    for (r, a) in [(arc.r0, arc.a0), (arc.r0, arc.a1), (arc.r1, arc.a0), (arc.r1, arc.a1)] {
        add(pt(r, a));
    }
    // Every quarter-turn the sweep crosses puts the outer radius at an axis extreme, which
    // the four corners above miss (a sector spanning north bulges past both its ends).
    let mut k = (arc.a0 / FRAC_PI_2).ceil();
    while k * FRAC_PI_2 <= arc.a1 {
        add(pt(arc.r1, k * FRAC_PI_2));
        k += 1.0;
    }
    [xs[0] - 1.0, ys[0] - 1.0, xs[1] - xs[0] + 2.0, ys[1] - ys[0] + 2.0]
}

/// Display name for a provenance [`Group`] (spec §6 order).
fn group_name(g: Group) -> &'static str {
    match g {
        Group::Dev => "Dev",
        Group::Browser => "Browser",
        Group::Desktop => "Desktop",
        Group::System => "System",
        Group::Shell => "Shell",
        Group::Other => "Other",
    }
}

/// The AI suggester rendered as a centered floating card (not a bottom band): an accent
/// header and a rich body, drawn over the terminal with the grid clipped into a hole
/// behind it. `body_lines` sizes the card height.
struct AiCard<'a> {
    title: &'a str,
    body_spans: &'a [BodySpan],
}

/// How loud a transient toast is. `Note` is a quiet "nothing happened, and that's fine"
/// (empty clipboard); `Error` is "the action failed" and gets the warning color and a
/// longer dwell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ToastLevel {
    Note,
    Error,
}

impl ToastLevel {
    /// How long a toast of this level stays on screen.
    fn dwell(self) -> std::time::Duration {
        match self {
            ToastLevel::Note => TOAST_NOTE,
            ToastLevel::Error => TOAST_ERROR,
        }
    }
}

/// A transient, non-blocking message in the bottom-right corner: one line, no key to
/// dismiss it, gone on its own after [`ToastLevel::dwell`]. The lightweight counterpart
/// to the modal overlays (OSC-52 consent, link confirm, paste confirm) — use it for
/// anything the user should notice but need not answer. Only one is live at a time; a
/// newer toast replaces an older one.
struct Toast {
    text: String,
    level: ToastLevel,
    until: std::time::Instant,
}

impl Toast {
    /// Whether this toast should still be drawn at `now`.
    fn visible_at(&self, now: std::time::Instant) -> bool {
        now < self.until
    }
}

/// A live toast handed to the renderer for one frame.
struct ToastView<'a> {
    text: &'a str,
    level: ToastLevel,
}

/// What a clipboard read gave us. Separating "no clipboard at all" from "the backend
/// errored" from "there was nothing there" is the whole point: before this, all three
/// were the same silent no-op (see the Wayland `arboard` backend bug, PR #158).
enum ClipRead {
    Text(String),
    /// The read succeeded but there was nothing to paste.
    Empty,
    /// No clipboard handle at all — `Clipboard::new()` failed at startup.
    Unavailable,
    /// The backend returned an error; the string is its message.
    Failed(String),
}

/// The toast a clipboard read deserves, or `None` when there is text to paste. An empty
/// clipboard is the user's own doing, so it gets a quiet note; the other two are real
/// failures the user cannot otherwise see.
fn clip_read_toast(read: &ClipRead) -> Option<(ToastLevel, String)> {
    match read {
        ClipRead::Text(_) => None,
        ClipRead::Empty => Some((ToastLevel::Note, "Clipboard is empty".to_string())),
        ClipRead::Unavailable => {
            Some((ToastLevel::Error, "Clipboard unavailable — no backend for this session".to_string()))
        }
        ClipRead::Failed(e) => Some((ToastLevel::Error, format!("Clipboard read failed: {}", first_line(e)))),
    }
}

/// The pixel rect `[x, y, w, h]` of the toast box: bottom-right of the grid band, floating
/// over it (it reserves no rows, so nothing reflows when it appears or goes). Clamped to
/// the window, and to the band's top when the window is too short to hold it below.
fn toast_rect(cells: usize, cell_w: f32, line_h: f32, win_w: f32, grid_top: f32, grid_bottom: f32) -> [f32; 4] {
    const MARGIN: f32 = 12.0;
    const INNER: f32 = 10.0;
    let bh = line_h + 8.0;
    let bw = (cells as f32 * cell_w + 2.0 * INNER).min((win_w - 2.0 * MARGIN).max(1.0));
    let x = (win_w - bw - MARGIN).max(MARGIN);
    let y = (grid_bottom - bh - MARGIN).max(grid_top + 2.0);
    [x, y, bw, bh]
}

/// The first line of `s`, trimmed and capped — backend errors can be long and multi-line,
/// and the toast is one line in the corner.
fn first_line(s: &str) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    if line.chars().count() > 80 {
        let cut: String = line.chars().take(79).collect();
        format!("{cut}…")
    } else {
        line.to_string()
    }
}

/// How OSC-52 clipboard **writes** are handled (spec §13 / N5 escape hardening). Default is
/// `Ask` — a consent modal per write — set by `SAMPA_OSC52` (`allow` = always, no prompt;
/// `deny` = always drop, no prompt; anything else / unset = ask). Reads are always dropped.
#[derive(Clone, Copy, PartialEq)]
enum Osc52Policy {
    Allow,
    Deny,
    Ask,
}

/// The axis a split node tiles along: side-by-side columns (`Ctrl+Shift+R`) or stacked rows
/// (`Ctrl+Shift+B`). A layout nests these freely (a column of rows, a row of columns…).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SplitDir {
    Vertical,
    Horizontal,
}

/// A recursive split layout: a single session (`Leaf`) or a row/column of children that share an
/// axis (`Split`). Splitting a leaf whose parent runs the other way wraps it in a new `Split`, so
/// layouts nest to any depth. The tree holds only the current tab's split view; any tab op resets
/// it to a single `Leaf`, so the leaf session indices it stores stay valid.
#[derive(Clone, PartialEq, Debug)]
enum Layout {
    Leaf(usize),
    Split { dir: SplitDir, ratios: Vec<f32>, kids: Vec<Layout> },
}

/// A pixel rectangle used for laying panes and dividers out.
#[derive(Clone, Copy, PartialEq, Debug)]
struct PaneRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// A divider strip between two siblings: its pixel `rect`, whether it separates columns
/// (`vertical`), and the `path`+`idx` locating the boundary in the tree (for drag-resize).
/// `node` is the parent split's own rect, so a drag can convert the cursor to a boundary fraction.
struct DividerInfo {
    rect: PaneRect,
    vertical: bool,
    path: Vec<usize>,
    idx: usize,
    node: PaneRect,
}

impl Layout {
    /// True for a lone pane (the classic single-pane view).
    fn is_single(&self) -> bool {
        matches!(self, Layout::Leaf(_))
    }

    /// Session indices of every leaf in traversal order (left-to-right, top-to-bottom) — the
    /// order panes are snapshotted, laid out and rendered in.
    fn leaves(&self) -> Vec<usize> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves(&self, out: &mut Vec<usize>) {
        match self {
            Layout::Leaf(s) => out.push(*s),
            Layout::Split { kids, .. } => {
                for k in kids {
                    k.collect_leaves(out);
                }
            }
        }
    }

    fn leaf_count(&self) -> usize {
        match self {
            Layout::Leaf(_) => 1,
            Layout::Split { kids, .. } => kids.iter().map(Layout::leaf_count).sum(),
        }
    }

    /// The tree path (child indices) to the `target`-th leaf in traversal order, or `None`.
    fn leaf_path(&self, target: usize) -> Option<Vec<usize>> {
        let mut path = Vec::new();
        let mut n = 0usize;
        self.find_leaf_path(target, &mut n, &mut path).then_some(path)
    }

    fn find_leaf_path(&self, target: usize, n: &mut usize, path: &mut Vec<usize>) -> bool {
        match self {
            Layout::Leaf(_) => {
                let hit = *n == target;
                *n += 1;
                hit
            }
            Layout::Split { kids, .. } => {
                for (i, k) in kids.iter().enumerate() {
                    path.push(i);
                    if k.find_leaf_path(target, n, path) {
                        return true;
                    }
                    path.pop();
                }
                false
            }
        }
    }

    /// Mutable reference to the node at `path` (child indices from the root).
    fn node_at_mut(&mut self, path: &[usize]) -> &mut Layout {
        let mut n = self;
        for &p in path {
            if let Layout::Split { kids, .. } = n {
                n = &mut kids[p];
            }
        }
        n
    }

    /// Split the leaf at `path` in direction `dir`, adding `new` beside it. If the leaf's parent
    /// already tiles along `dir`, `new` joins as a sibling (extending that split); otherwise the
    /// leaf is wrapped in a fresh `Split`. Ratios in the affected node are re-equalised.
    fn split_leaf(&mut self, path: &[usize], dir: SplitDir, new: usize) {
        let Some((&pos, parent_path)) = path.split_last() else {
            // The whole layout is a single leaf: wrap the root.
            let old = std::mem::replace(self, Layout::Leaf(new));
            *self = Layout::Split { dir, ratios: equal_ratios(2), kids: vec![old, Layout::Leaf(new)] };
            return;
        };
        let parent = self.node_at_mut(parent_path);
        if let Layout::Split { dir: pdir, ratios, kids } = parent {
            if *pdir == dir {
                kids.insert(pos + 1, Layout::Leaf(new));
                *ratios = equal_ratios(kids.len());
                return;
            }
            // Parent runs the other way: wrap just this child in a new perpendicular split.
            let leaf = std::mem::replace(&mut kids[pos], Layout::Leaf(new));
            kids[pos] = Layout::Split { dir, ratios: equal_ratios(2), kids: vec![leaf, Layout::Leaf(new)] };
        }
    }
}

/// Assign a pixel rect to each leaf in traversal order, dividing each `Split`'s rect along its
/// axis by the node ratios with `divider`-pixel gaps. Parallel to [`Layout::leaves`]. Pure, so the
/// nested geometry is unit-tested.
fn layout_rects(node: &Layout, rect: PaneRect, divider: f32, out: &mut Vec<PaneRect>) {
    match node {
        Layout::Leaf(_) => out.push(rect),
        Layout::Split { dir, ratios, kids } => {
            let total = if *dir == SplitDir::Vertical { rect.w } else { rect.h };
            let ext = pane_extents(ratios, total, divider);
            for (k, (off, size)) in kids.iter().zip(ext) {
                let sub = if *dir == SplitDir::Vertical {
                    PaneRect { x: rect.x + off, y: rect.y, w: size, h: rect.h }
                } else {
                    PaneRect { x: rect.x, y: rect.y + off, w: rect.w, h: size }
                };
                layout_rects(k, sub, divider, out);
            }
        }
    }
}

/// Collect every divider strip (with the tree path to its split node) for drawing and drag-resize.
fn layout_dividers(node: &Layout, rect: PaneRect, divider: f32, path: &mut Vec<usize>, out: &mut Vec<DividerInfo>) {
    let Layout::Split { dir, ratios, kids } = node else { return };
    let vertical = *dir == SplitDir::Vertical;
    let total = if vertical { rect.w } else { rect.h };
    let ext = pane_extents(ratios, total, divider);
    // A strip sits in the `divider`-wide gap after each pane but the last.
    for (i, &(off, size)) in ext.iter().take(kids.len().saturating_sub(1)).enumerate() {
        let strip = if vertical {
            PaneRect { x: rect.x + off + size, y: rect.y, w: divider, h: rect.h }
        } else {
            PaneRect { x: rect.x, y: rect.y + off + size, w: rect.w, h: divider }
        };
        out.push(DividerInfo { rect: strip, vertical, path: path.clone(), idx: i, node: rect });
    }
    for (ci, k) in kids.iter().enumerate() {
        let (off, size) = ext[ci];
        let sub = if vertical {
            PaneRect { x: rect.x + off, y: rect.y, w: size, h: rect.h }
        } else {
            PaneRect { x: rect.x, y: rect.y + off, w: rect.w, h: size }
        };
        path.push(ci);
        layout_dividers(k, sub, divider, path, out);
        path.pop();
    }
}

/// One pane's grid to render this frame: its snapshot and the absolute pixel rect `[x, x+w] ×
/// [y, y+h]` it occupies (its row 0 anchors at `y`). A single pane fills the whole grid region;
/// split panes get sub-rects from the layout tree. `focused` gets the bright cursor. The renderer
/// clips each pane's glyphs to the current grid band, so a top/bottom overlay covers it cleanly.
struct PaneRender<'a> {
    snap: &'a Snapshot,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    focused: bool,
    /// `(row, start_col, end_col)` of a Ctrl-hovered link to accent-underline (focused pane).
    hovered_link: Option<(usize, usize, usize)>,
}

/// Clip a pane's vertical extent `[y, y+h]` to the grid band `[grid_top, grid_bottom]`, returning
/// `(vp_y, clip_top, clip_bottom)` — the row-0 origin and the band rows are drawn within. A top or
/// bottom overlay narrows the band, so the pane is covered rather than reflowed.
fn pane_band(y: f32, h: f32, grid_top: f32, grid_bottom: f32) -> (f32, f32, f32) {
    (y, y.max(grid_top), (y + h).min(grid_bottom))
}

/// Smallest fraction a split pane may shrink to when dragging a divider (keeps each pane usable).
const PANE_MIN_FRAC: f32 = 0.08;

/// Equal split ratios for `n` panes (each `1/n`) — the default before any divider drag.
fn equal_ratios(n: usize) -> Vec<f32> {
    let n = n.max(1);
    vec![1.0 / n as f32; n]
}

/// Lay `ratios` (summing to ~1) into `(offset, size)` per pane across `total`, with `divider`
/// pixels of gap between them. Pane `i` occupies `[offset_i, offset_i + size_i]`. Reduces
/// exactly to equal division when the ratios are equal. Pure, so the geometry is unit-tested.
fn pane_extents(ratios: &[f32], total: f32, divider: f32) -> Vec<(f32, f32)> {
    let n = ratios.len();
    let usable = (total - (n.saturating_sub(1)) as f32 * divider).max(0.0);
    let mut out = Vec::with_capacity(n);
    let mut off = 0.0;
    for &r in ratios {
        let size = (r * usable).max(0.0);
        out.push((off, size));
        off += size + divider;
    }
    out
}

/// Move the boundary between pane `idx` and `idx+1` to fraction `boundary` (0..1 of the total),
/// keeping every other pane fixed and both neighbours ≥ `PANE_MIN_FRAC`. Returns the new ratios.
/// Pure, so the drag math is unit-tested.
fn adjust_divider(ratios: &[f32], idx: usize, boundary: f32) -> Vec<f32> {
    let mut out = ratios.to_vec();
    if idx + 1 >= out.len() {
        return out;
    }
    let before: f32 = out[..idx].iter().sum();
    let pair = out[idx] + out[idx + 1]; // the two panes share this span; the rest stay put
    // Desired left ratio = boundary minus everything to its left, clamped so both keep the min.
    let left = (boundary - before).clamp(PANE_MIN_FRAC, pair - PANE_MIN_FRAC);
    out[idx] = left;
    out[idx + 1] = pair - left;
    out
}

/// The `du` disk-usage overlay for one frame: the laid-out chart, a breadcrumb/status
/// title, and an optional centered message shown instead of it (scanning / timeout /
/// empty). Exactly one of `boxes` (the squarified treemap, spec-du-treemap.md) and `arcs`
/// (the rings, spec-du-rings.md) is populated, per `rings`.
struct DuView<'a> {
    boxes: &'a [DuBox],
    arcs: &'a [DuArc],
    rings: bool,
    /// The marked cell — an index into whichever of `boxes`/`arcs` is populated, set by
    /// the pointer or the arrow keys. Drawn a shade brighter than its neighbours.
    hover: Option<usize>,
    /// Centre, radius and label of the rings' hub (the directory in view).
    hub: Option<&'a ([f32; 2], f32, String)>,
    title: &'a str,
    msg: Option<&'a str>,
}

/// Side effects the VT engine raises during parsing, forwarded from the parser
/// thread to the main loop (which owns the PTY, window, and clipboard).
enum AppEvent {
    Title(String),
    ClipboardStore(String),
    Bell,
}

/// Alacritty `EventListener` that funnels VT events off the parser thread (§13).
/// **Query replies** (DA/DSR/DECRQSS, OSC 4/10/11 color) go to `reply_tx` and are
/// written to the PTY **synchronously, in stream order**, by the parser thread — apps
/// that block on a reply must see it before anything else. Title/clipboard/bell go to
/// `app_tx` for the UI thread. OSC-52 **reads** and pixel size probes are dropped so
/// nothing echoes attacker-controlled data back to input.
struct EventProxy {
    reply_tx: std::sync::mpsc::Sender<Reply>,
    app_tx: std::sync::mpsc::Sender<AppEvent>,
}

impl EventListener for EventProxy {
    fn send_event(&self, event: TermEvent) {
        match event {
            TermEvent::PtyWrite(s) => {
                let _ = self.reply_tx.send(Reply::Bytes(s.into_bytes()));
            }
            TermEvent::ColorRequest(idx, fmt) => {
                // Resolved against the live color table at drain time (§ color queries).
                let _ = self.reply_tx.send(Reply::Color(idx, fmt));
            }
            TermEvent::Title(s) => {
                let _ = self.app_tx.send(AppEvent::Title(s));
            }
            TermEvent::ResetTitle => {
                let _ = self.app_tx.send(AppEvent::Title(String::new()));
            }
            TermEvent::ClipboardStore(_, s) => {
                let _ = self.app_tx.send(AppEvent::ClipboardStore(s));
            }
            TermEvent::Bell => {
                let _ = self.app_tx.send(AppEvent::Bell);
            }
            // Dropped: ClipboardLoad (deny reads), TextAreaSizeRequest (pixels), and
            // cosmetic/lifecycle events (Wakeup, MouseCursorDirty, …).
            _ => {}
        }
    }
}

/// The default RGB for a color index when the app hasn't set one — never attacker input.
fn palette_rgb(idx: usize) -> Rgb {
    let [r, g, b] = match idx {
        257 => DEFAULT_BG,                 // Background
        i if i < 256 => xterm256(i as u8), // palette entry
        _ => DEFAULT_FG,                   // Foreground(256)/Cursor(258)/other
    };
    Rgb { r, g, b }
}

/// A reply the parser thread must send back to the PTY. Color queries are resolved
/// against the *live* color table at drain time (so an OSC 4/10/11 *set* is reflected),
/// which is why they carry the formatter rather than pre-rendered bytes.
enum Reply {
    Bytes(Vec<u8>),
    Color(usize, Arc<dyn Fn(Rgb) -> String + Send + Sync>),
}

/// Turn a queued `Reply` into bytes, reading the current color for a color query.
fn resolve_reply<L: EventListener>(reply: Reply, term: &Term<L>) -> Vec<u8> {
    match reply {
        Reply::Bytes(b) => b,
        Reply::Color(idx, fmt) => {
            let rgb = term.colors()[idx].unwrap_or_else(|| palette_rgb(idx));
            fmt(rgb).into_bytes()
        }
    }
}

/// Strip control characters and cap length — OSC 0/2 titles are attacker-controlled.
fn sanitize_title(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(256).collect()
}

// --- DECRQCRA — request checksum of rectangular area (conformance, §13/§17) ---
//
// `CSI Pid ; Pp ; Pt ; Pl ; Pb ; Pr * y` asks for a checksum of a screen rectangle so
// tools like esctest can read the grid back. Alacritty ignores it, so we watch the
// output stream for the sequence and reply with the raw 16-bit sum of the rectangle's
// codepoints (empty = 0x20) as `DCS Pid ! ~ HHHH ST` — the convention esctest selects
// with `--xterm-checksum 334`.

#[derive(Debug, PartialEq)]
struct Decrqcra {
    pid: u16,
    top: Option<u16>,
    left: Option<u16>,
    bottom: Option<u16>,
    right: Option<u16>,
}

#[derive(Default, PartialEq)]
enum DecrqcraState {
    #[default]
    Ground,
    Esc,
    Csi,
    /// Inside an `OSC … (ST|BEL)` string — accumulated to detect OSC 133 prompt markers.
    Osc,
    /// Saw `ESC` while in an OSC string — a `\` next closes it (ST).
    OscEsc,
}

/// Incremental watcher for DECRQCRA requests in the PTY output stream (survives chunk
/// splits). Returns, per completed request, the byte offset just past it so the caller
/// can advance the VT parser up to that point before computing the checksum.
#[derive(Default)]
struct DecrqcraScanner {
    state: DecrqcraState,
    params: Vec<u16>,
    seen: Vec<bool>, // per-param: had ≥1 digit (empty `;;` vs explicit `0`, for XTWINOPS)
    cur: u32,
    cur_seen: bool, // a digit was consumed for the parameter being accumulated
    star: bool,     // saw '*' intermediate (DECRQCRA)
    bang: bool,     // saw '!' intermediate (DECSTR)
    private: bool,  // saw a leading '?' private marker (DEC private modes)
    kbd: u8,        // saw a leading '>'/'<'/'=' kitty-keyboard marker (0 = none)
    bad: bool,      // saw a disqualifying intermediate / private marker
    osc: Vec<u8>,   // OSC string head (capped) — enough to spot an `OSC 133 ; X` marker
}

/// Something the output-stream scanner extracts that alacritty leaves unhandled and
/// we must act on: a rectangular-area checksum request, or a soft reset.
enum ScanEvent {
    Decrqcra(Decrqcra),
    Decstr,
    /// XTWINOPS resize in **cells** (`CSI 8 ; rows ; cols t`, or DECSLPP `CSI Ps t`).
    /// `None` keeps that dimension; an explicit `0` resolves to the display maximum.
    Resize { rows: Option<u16>, cols: Option<u16> },
    /// XTWINOPS resize in **pixels** (`CSI 4 ; h ; w t`); converted to cells against the
    /// fixed cell metrics. Same `None` = keep, `0` = maximize convention.
    ResizePixels { h: Option<u16>, w: Option<u16> },
    /// A window/size **report** query (`CSI 11/13/14/15/16/19 t`). The reply is built
    /// from the live grid plus the fixed metrics at drain time.
    WinopReport(u16),
    /// DEC private mode `?1048` (save/restore cursor) — the engine leaves it unhandled,
    /// so we translate it to the DECSC/DECRC (`ESC 7` / `ESC 8`) it supports. `save` is
    /// the SET (`h`) direction; RESET (`l`) restores.
    SaveRestoreCursor { save: bool },
    /// DEC device-status report query (`CSI ? Ps [; Pid] n`, DECDSR) — vte only handles
    /// the non-private DSR, so these go unanswered. Replied to at drain time (DECXCPR
    /// needs the live cursor; DECCKSR echoes the Pid).
    Decdsr { ps: u16, pid: Option<u16> },
    /// Selective erase (`CSI ? Ps J` DECSED / `CSI ? Ps K` DECSEL) — the engine ignores
    /// the private erase. With no DECSCA protection tracked (all cells unprotected), it
    /// is equivalent to plain ED/EL, which we inject. `line` = DECSEL (`K`).
    SelectiveErase { line: bool, ps: u16 },
    /// A set/reset of a shadowed modifiable mode (SM/RM `CSI Ps h/l`, DECSET/DECRESET
    /// `CSI ? Ps h/l`) whose DECRQM state the engine can't report — recorded so we can.
    SetMode { dec: bool, mode: u16, set: bool },
    /// An OSC 133 shell-integration (FinalTerm/FTCS) marker, `kind` = the sub-command
    /// letter: `A` prompt-start, `B` command-start, `C` command-executed, `D` finished.
    /// Used to locate the command on the prompt line exactly (no prompt-glyph guessing).
    Osc133 { kind: u8 },
    /// A **kitty keyboard protocol** mode change/query. The VT engine exposes the mode flags
    /// but never parses these `… u` sequences, so we keep a shadow stack and answer the query.
    KittyKeyboard(KittyKbd),
}

/// A kitty keyboard protocol operation (its `… u` escape): push a flag set, set the current
/// flags (mode 1 replace / 2 set-bits / 3 clear-bits), pop N entries, or report the flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KittyKbd {
    Push(u8),    // CSI > flags u
    Set(u8, u8), // CSI = flags ; mode u
    Pop(u16),    // CSI < number u
    Query,       // CSI ? u
}

/// The five kitty keyboard flag bits we track (mask); higher bits are ignored.
const KITTY_KBD_FLAGS: u8 = 0b1_1111;
/// Bound the mode stack so a runaway app can't grow it without limit (kitty's own cap).
const KITTY_KBD_MAX_STACK: usize = 16;

/// Apply a kitty keyboard op to the shadow mode `stack` (the current flags are its top). Push
/// adds a flag set, Set replaces (mode 1) / ORs (2) / clears (3) the top's bits, Pop removes
/// entries; Query returns the reply bytes `CSI ? <flags> u`. Pure, so it's unit-tested.
fn apply_kitty_keyboard(stack: &mut Vec<u8>, op: KittyKbd) -> Option<Vec<u8>> {
    match op {
        KittyKbd::Push(flags) => {
            if stack.len() >= KITTY_KBD_MAX_STACK {
                stack.remove(0);
            }
            stack.push(flags & KITTY_KBD_FLAGS);
            None
        }
        KittyKbd::Set(flags, mode) => {
            let cur = stack.last().copied().unwrap_or(0);
            let f = flags & KITTY_KBD_FLAGS;
            let new = match mode {
                2 => cur | f,  // set the given bits
                3 => cur & !f, // reset the given bits
                _ => f,        // 1 (default): replace all flags
            };
            match stack.last_mut() {
                Some(top) => *top = new,
                None => stack.push(new),
            }
            None
        }
        KittyKbd::Pop(n) => {
            for _ in 0..n {
                stack.pop();
            }
            None
        }
        KittyKbd::Query => {
            let flags = stack.last().copied().unwrap_or(0);
            Some(format!("\x1b[?{flags}u").into_bytes())
        }
    }
}

impl DecrqcraScanner {
    fn new() -> Self {
        Self::default()
    }

    fn enter_csi(&mut self) {
        self.state = DecrqcraState::Csi;
        self.params.clear();
        self.seen.clear();
        self.cur = 0;
        self.cur_seen = false;
        self.star = false;
        self.bang = false;
        self.private = false;
        self.kbd = 0;
        self.bad = false;
    }

    fn enter_osc(&mut self) {
        self.state = DecrqcraState::Osc;
        self.osc.clear();
    }

    /// If the just-closed OSC string was an `OSC 133 ; X` marker, its sub-command letter.
    fn osc133_kind(&self) -> Option<u8> {
        // Body looks like `133;B` (optionally `133;B;...`); we only need the letter.
        let rest = self.osc.strip_prefix(b"133;")?;
        match rest.first().copied() {
            Some(k @ (b'A' | b'B' | b'C' | b'D')) => Some(k),
            _ => None,
        }
    }

    /// Finalize the parameter currently being accumulated into `params`/`seen`.
    fn push_param(&mut self) {
        self.params.push(self.cur.min(0xffff) as u16);
        self.seen.push(self.cur_seen);
        self.cur = 0;
        self.cur_seen = false;
    }

    /// Build the XTWINOPS event for a completed `CSI … t`, or `None` if it's an op we
    /// leave to the engine (18/22/23) or don't act on. `params[0]` selects the op.
    fn winop(&self) -> Option<ScanEvent> {
        let op = *self.params.first()?;
        let present = |i: usize| self.seen.get(i).copied().unwrap_or(false);
        let val = |i: usize| self.params.get(i).copied().unwrap_or(0);
        // Resolve a resize dimension: omitted → keep (None); explicit 0 → maximize to
        // the display; otherwise the given value.
        let dim = |i: usize, max: u16| -> Option<u16> {
            if !present(i) {
                None
            } else if val(i) == 0 {
                Some(max)
            } else {
                Some(val(i))
            }
        };
        match op {
            4 => Some(ScanEvent::ResizePixels {
                h: dim(1, DISPLAY_H_PX),
                w: dim(2, DISPLAY_W_PX),
            }),
            8 => Some(ScanEvent::Resize {
                rows: dim(1, DISPLAY_ROWS),
                cols: dim(2, DISPLAY_COLS),
            }),
            11 | 13 | 14 | 15 | 16 | 19 => Some(ScanEvent::WinopReport(op)),
            // DECSLPP: `CSI Ps t` with Ps ≥ 24 sets the line count, keeping columns.
            op if op >= 24 => Some(ScanEvent::Resize { rows: Some(op), cols: None }),
            _ => None,
        }
    }

    fn request(&self) -> Decrqcra {
        let p = |i: usize| self.params.get(i).copied().filter(|&v| v > 0);
        Decrqcra {
            pid: self.params.first().copied().unwrap_or(0),
            top: p(2),
            left: p(3),
            bottom: p(4),
            right: p(5),
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<(usize, ScanEvent)> {
        let mut out = Vec::new();
        for (i, &b) in bytes.iter().enumerate() {
            match self.state {
                DecrqcraState::Ground => {
                    if b == 0x1b {
                        self.state = DecrqcraState::Esc;
                    }
                }
                DecrqcraState::Esc => match b {
                    b'[' => self.enter_csi(),
                    b']' => self.enter_osc(),
                    0x1b => {}
                    _ => self.state = DecrqcraState::Ground,
                },
                // Accumulate the OSC head (capped); BEL or ST (ESC \) closes it. On close,
                // an `OSC 133 ; X` marker is emitted so the pump can locate the command.
                DecrqcraState::Osc => match b {
                    0x07 => {
                        if let Some(kind) = self.osc133_kind() {
                            out.push((i + 1, ScanEvent::Osc133 { kind }));
                        }
                        self.state = DecrqcraState::Ground;
                    }
                    0x1b => self.state = DecrqcraState::OscEsc,
                    _ => {
                        if self.osc.len() < 8 {
                            self.osc.push(b);
                        }
                    }
                },
                DecrqcraState::OscEsc => {
                    if b == b'\\' {
                        if let Some(kind) = self.osc133_kind() {
                            out.push((i + 1, ScanEvent::Osc133 { kind }));
                        }
                    }
                    self.state = DecrqcraState::Ground;
                }
                DecrqcraState::Csi => match b {
                    b'0'..=b'9' => {
                        self.cur = self.cur.saturating_mul(10).saturating_add((b - b'0') as u32);
                        self.cur_seen = true;
                    }
                    b';' => self.push_param(),
                    0x2a => self.star = true, // '*'
                    0x21 => self.bang = true, // '!'
                    // A leading '?' is the DEC-private marker; anywhere else it disqualifies.
                    b'?' if self.params.is_empty() && !self.cur_seen && !self.private => {
                        self.private = true
                    }
                    // A leading '>'/'<'/'=' is the kitty-keyboard marker (for the `… u` forms).
                    b'>' | b'<' | b'=' if self.params.is_empty() && !self.cur_seen && self.kbd == 0 => {
                        self.kbd = b
                    }
                    0x40..=0x7e => {
                        self.push_param(); // finalize the trailing parameter
                        if !self.bad {
                            if b == b'y' && self.star && !self.bang {
                                // DECRQCRA: CSI … * y
                                out.push((i + 1, ScanEvent::Decrqcra(self.request())));
                            } else if b == b'p' && self.bang && !self.star {
                                // DECSTR: CSI ! p
                                out.push((i + 1, ScanEvent::Decstr));
                            } else if b == b't' && !self.star && !self.bang && !self.private {
                                // XTWINOPS (`CSI … t`): resize / DECSLPP / size reports.
                                if let Some(ev) = self.winop() {
                                    out.push((i + 1, ev));
                                }
                            } else if b == b'u' && !self.star && !self.bang {
                                // Kitty keyboard protocol: `> flags` push, `= flags ; mode`
                                // set, `< n` pop, `? ` report. (The VT engine ignores these.)
                                let p0 = self.params.first().copied().unwrap_or(0);
                                let ev = match self.kbd {
                                    b'>' => Some(KittyKbd::Push(p0 as u8)),
                                    b'=' => Some(KittyKbd::Set(p0 as u8, self.params.get(1).copied().unwrap_or(1) as u8)),
                                    b'<' => Some(KittyKbd::Pop(self.params.first().copied().unwrap_or(1).max(1))),
                                    _ if self.private => Some(KittyKbd::Query),
                                    _ => None,
                                };
                                if let Some(k) = ev {
                                    out.push((i + 1, ScanEvent::KittyKeyboard(k)));
                                }
                            } else if (b == b'h' || b == b'l')
                                && self.private
                                && !self.star
                                && !self.bang
                                && self.params.first() == Some(&1048)
                            {
                                // DEC private ?1048 (save/restore cursor) → DECSC/DECRC.
                                out.push((
                                    i + 1,
                                    ScanEvent::SaveRestoreCursor { save: b == b'h' },
                                ));
                            } else if (b == b'h' || b == b'l') && !self.star && !self.bang {
                                // SM/RM (`CSI Ps h/l`) or DECSET/DECRESET (`CSI ? Ps h/l`):
                                // shadow the set/reset of modes we track for DECRQM.
                                for &m in &self.params {
                                    if decrqm_modifiable_mode(self.private, m) {
                                        out.push((
                                            i + 1,
                                            ScanEvent::SetMode { dec: self.private, mode: m, set: b == b'h' },
                                        ));
                                    }
                                }
                            } else if b == b'n' && self.private && !self.star && !self.bang {
                                // DECDSR: CSI ? Ps [; Pid] n — device-status report.
                                out.push((
                                    i + 1,
                                    ScanEvent::Decdsr {
                                        ps: self.params.first().copied().unwrap_or(0),
                                        pid: self.params.get(1).copied(),
                                    },
                                ));
                            } else if (b == b'J' || b == b'K') && self.private && !self.star && !self.bang {
                                // DECSED (`? J`) / DECSEL (`? K`): no protection tracked,
                                // so translate to plain ED/EL.
                                out.push((
                                    i + 1,
                                    ScanEvent::SelectiveErase {
                                        line: b == b'K',
                                        ps: self.params.first().copied().unwrap_or(0),
                                    },
                                ));
                            }
                        }
                        self.state = DecrqcraState::Ground;
                    }
                    0x20..=0x2f | 0x3a..=0x3f => self.bad = true, // other intermediate / private
                    _ => self.state = DecrqcraState::Ground,       // C0 etc. → abort
                },
            }
        }
        out
    }
}

/// Soft-reset (DECSTR) is unhandled by the VT engine (vte only dispatches `$p`/`?$p`
/// for `CSI p`), so we synthesize the state reset it must perform: origin mode off,
/// full scroll region, replace/insert off, normal cursor keys, cursor shown, default
/// SGR, and cursor home. Injected into the parser at the point the `CSI ! p` appears.
const DECSTR_RESET: &[u8] = b"\x1b[?6l\x1b[r\x1b[4l\x1b[?1l\x1b[?25h\x1b[m\x1b[H";

// --- DECRQSS — request selection/setting status string (§17) -----------------
// alacritty doesn't answer `DCS $ q <Pt> ST`, so we watch the stream for it and
// reply `DCS 1 $ r <value> <Pt> ST` (or `DCS 0 $ r ST` for unsupported queries).

#[derive(Default, PartialEq)]
enum DcsState {
    #[default]
    Ground,
    Esc,
    Dcs,
    EscInDcs,
}

/// Accumulates `DCS … ST/BEL` bodies and yields the ones that begin `$q` (DECRQSS),
/// returning the query name `Pt` (the bytes after `$q`). Bodies are tiny; capped.
#[derive(Default)]
struct DcsScanner {
    state: DcsState,
    buf: Vec<u8>,
    over: bool,
}

impl DcsScanner {
    fn new() -> Self {
        Self::default()
    }

    fn finish(&mut self) -> Option<Vec<u8>> {
        let out = (!self.over && self.buf.starts_with(b"$q")).then(|| self.buf[2..].to_vec());
        self.buf.clear();
        self.over = false;
        self.state = DcsState::Ground;
        out
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for &b in bytes {
            match self.state {
                DcsState::Ground => {
                    if b == 0x1b {
                        self.state = DcsState::Esc;
                    }
                }
                DcsState::Esc => match b {
                    b'P' => {
                        self.state = DcsState::Dcs;
                        self.buf.clear();
                        self.over = false;
                    }
                    0x1b => {}
                    _ => self.state = DcsState::Ground,
                },
                DcsState::Dcs => match b {
                    0x07 => out.extend(self.finish()),
                    0x1b => self.state = DcsState::EscInDcs,
                    _ => {
                        if self.buf.len() < 64 {
                            self.buf.push(b);
                        } else {
                            self.over = true;
                        }
                    }
                },
                DcsState::EscInDcs => match b {
                    b'\\' => out.extend(self.finish()),
                    _ => {
                        self.buf.clear();
                        self.state = if b == 0x1b { DcsState::Esc } else { DcsState::Ground };
                    }
                },
            }
        }
        out
    }
}

/// Reconstruct the current SGR parameters from the pen (cursor template) for DECRQSS.
fn sgr_from_template<L: EventListener>(term: &Term<L>) -> String {
    let f = term.grid().cursor.template.flags;
    let mut s = String::from("0");
    for (flag, code) in [
        (Flags::BOLD, "1"),
        (Flags::DIM, "2"),
        (Flags::ITALIC, "3"),
        (Flags::UNDERLINE, "4"),
        (Flags::INVERSE, "7"),
        (Flags::HIDDEN, "8"),
        (Flags::STRIKEOUT, "9"),
    ] {
        if f.contains(flag) {
            s.push(';');
            s.push_str(code);
        }
    }
    s
}

/// Build the DECRQSS reply for query `pt`. Handles the fixed/tractable settings;
/// scroll-region/margins/cursor-style need private engine state and report invalid.
fn decrqss_reply<L: EventListener>(pt: &[u8], term: &Term<L>) -> Vec<u8> {
    let body = match pt {
        b"\"p" => "1$r64;1\"p".to_string(),                 // DECSCL: VT level 4, 7-bit
        b"\"q" => "1$r1\"q".to_string(),                    // DECSCA (default)
        b"m" => format!("1$r{}m", sgr_from_template(term)), // SGR
        b"+q" | b"*}" | b"$}" | b"*x" => {
            format!("1$r0{}", String::from_utf8_lossy(pt)) // report 0 for these
        }
        _ => "0$r".to_string(), // unsupported → invalid
    };
    format!("\x1bP{body}\x1b\\").into_bytes()
}

// --- Inline images (iTerm2 OSC 1337, §6.4) -----------------------------------
// alacritty has no image support, so we watch the output stream for
// `OSC 1337 ; File = <args> : <base64> ST`, decode it (with §13 OOM caps), and
// composite it into the GPU scene at the cursor.

const MAX_IMAGE_DIM: u32 = 4096; // reject absurd dimensions
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024; // decoded-source cap
const MAX_OSC_BYTES: usize = 12 * 1024 * 1024; // in-flight OSC accumulation cap
const MAX_IMAGES: usize = 32; // live image cap (oldest evicted)
const MAX_KITTY_STORED: usize = 32; // transmitted-but-unplaced kitty images kept for `a=p`

#[derive(Clone)]
struct DecodedImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// Decode an iTerm2 `1337;File=<args>:<base64>` OSC body into RGBA, enforcing caps.
fn parse_iterm_image(payload: &[u8]) -> Option<DecodedImage> {
    let rest = payload.strip_prefix(b"1337;File=")?;
    let colon = rest.iter().position(|&b| b == b':')?;
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&rest[colon + 1..])
        .ok()?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let rgba = image::load_from_memory(&bytes).ok()?.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 || width > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        return None;
    }
    Some(DecodedImage { width, height, rgba: rgba.into_raw() })
}

#[derive(Default, PartialEq)]
enum OscState {
    #[default]
    Ground,
    Esc,
    Osc,
    EscInOsc,
}

/// Watches the output stream for `OSC 1337 ; … ST/BEL` and returns the payloads of
/// completed image OSCs (only buffering ones that begin `1337;`, capped at
/// `MAX_OSC_BYTES`). Runs in parallel with the VT parser (which ignores OSC 1337).
#[derive(Default)]
struct ImageScanner {
    state: OscState,
    buf: Vec<u8>,
    is_image: bool,
    checked: bool,
    overflow: bool,
}

impl ImageScanner {
    fn new() -> Self {
        Self::default()
    }

    fn begin(&mut self) {
        self.state = OscState::Osc;
        self.buf.clear();
        self.is_image = true;
        self.checked = false;
        self.overflow = false;
    }

    fn push(&mut self, b: u8) {
        if self.overflow || !self.is_image {
            return;
        }
        self.buf.push(b);
        if self.buf.len() > MAX_OSC_BYTES {
            self.overflow = true;
            self.buf = Vec::new();
            self.is_image = false;
        } else if !self.checked && self.buf.len() >= 5 {
            self.checked = true;
            if !self.buf.starts_with(b"1337;") {
                self.is_image = false;
                self.buf = Vec::new();
            }
        }
    }

    fn finish(&mut self) -> Option<Vec<u8>> {
        let out = (self.is_image && !self.overflow && self.buf.starts_with(b"1337;"))
            .then(|| std::mem::take(&mut self.buf));
        self.buf = Vec::new();
        self.state = OscState::Ground;
        out
    }

    /// Yields `(offset, payload)` for each completed OSC-1337 image, where `offset` is the
    /// index just past the terminator — the point the pump advances the VT engine to before
    /// reading the cursor, so each image anchors where its sequence actually sits.
    fn feed(&mut self, bytes: &[u8]) -> Vec<(usize, Vec<u8>)> {
        let mut out = Vec::new();
        for (i, &b) in bytes.iter().enumerate() {
            match self.state {
                OscState::Ground => {
                    if b == 0x1b {
                        self.state = OscState::Esc;
                    }
                }
                OscState::Esc => match b {
                    b']' => self.begin(),
                    0x1b => {}
                    _ => self.state = OscState::Ground,
                },
                OscState::Osc => match b {
                    0x07 => out.extend(self.finish().map(|p| (i + 1, p))), // BEL terminator
                    0x1b => self.state = OscState::EscInOsc,
                    _ => self.push(b),
                },
                OscState::EscInOsc => match b {
                    b'\\' => out.extend(self.finish().map(|p| (i + 1, p))), // ST terminator
                    _ => {
                        self.buf = Vec::new();
                        self.state = if b == 0x1b { OscState::Esc } else { OscState::Ground };
                    }
                },
            }
        }
        out
    }
}

// --- Sixel graphics (DCS <params> q … ST, §6.4) ------------------------------
// alacritty ignores DCS sixel, so a parallel scanner captures the payload and
// `parse_sixel` rasterizes it into the same `DecodedImage`/`ImageStore` path the
// iTerm2 images use. The parser is pure and unit-tested.

/// Payload cap for one sixel image (raw command bytes), and a pixel cap on the result.
const MAX_SIXEL_BYTES: usize = 4 * 1024 * 1024;
const MAX_SIXEL_PIXELS: usize = 4_000_000;

/// Read a run of ASCII digits as a number, saturating; returns the value and next index.
fn sixel_num(data: &[u8], mut i: usize) -> (u32, usize) {
    let mut n = 0u32;
    while i < data.len() && data[i].is_ascii_digit() {
        n = n.saturating_mul(10).saturating_add((data[i] - b'0') as u32);
        i += 1;
    }
    (n, i)
}

/// The default sixel color registers: the 16 VT340-ish colors, rest black. Most sixels
/// define their own colors with `#n;2;r;g;b`, so this only backstops undefined registers.
fn default_sixel_palette() -> [[u8; 3]; 256] {
    let mut p = [[0u8; 3]; 256];
    let base = [
        [0, 0, 0], [205, 0, 0], [0, 205, 0], [205, 205, 0], [0, 0, 238], [205, 0, 205],
        [0, 205, 205], [229, 229, 229], [127, 127, 127], [255, 0, 0], [0, 255, 0],
        [255, 255, 0], [92, 92, 255], [255, 0, 255], [0, 255, 255], [255, 255, 255],
    ];
    for (i, c) in base.iter().enumerate() {
        p[i] = *c;
    }
    p
}

/// Walk sixel command `data` (the bytes after `q`), calling `emit(x, y, rgb)` for every
/// lit pixel. Handles color select/define (`#`), RLE (`!`), CR (`$`), LF (`-`), and the
/// sixel data bytes `?`..`~` (each = 6 vertical pixels). Colors resolve at emit time.
fn sixel_walk(data: &[u8], mut emit: impl FnMut(u32, u32, [u8; 3])) {
    let mut palette = default_sixel_palette();
    let mut color = palette[0];
    let (mut x, mut band) = (0u32, 0u32);
    let mut i = 0;
    let scale = |v: u32| ((v.min(100) * 255 + 50) / 100) as u8;
    while i < data.len() {
        match data[i] {
            b'#' => {
                let (n, j) = sixel_num(data, i + 1);
                i = j;
                let reg = (n & 0xff) as usize;
                if i < data.len() && data[i] == b';' {
                    // Definition: ;Pu;Px;Py;Pz — Pu=2 is RGB (0..100 each).
                    let (pu, j) = sixel_num(data, i + 1);
                    i = j;
                    let mut vals = [0u32; 3];
                    let mut k = 0;
                    while k < 3 && i < data.len() && data[i] == b';' {
                        let (v, j) = sixel_num(data, i + 1);
                        i = j;
                        vals[k] = v;
                        k += 1;
                    }
                    if pu == 2 {
                        palette[reg] = [scale(vals[0]), scale(vals[1]), scale(vals[2])];
                    }
                }
                color = palette[reg];
            }
            b'!' => {
                let (rep, j) = sixel_num(data, i + 1);
                i = j;
                let rep = rep.max(1);
                if i < data.len() && (0x3f..=0x7e).contains(&data[i]) {
                    let bits = data[i] - 0x3f;
                    for k in 0..rep {
                        for bit in 0..6u32 {
                            if bits & (1 << bit) != 0 {
                                emit(x + k, band * 6 + bit, color);
                            }
                        }
                    }
                    x += rep;
                    i += 1;
                }
            }
            b'$' => {
                x = 0;
                i += 1;
            }
            b'-' => {
                x = 0;
                band += 1;
                i += 1;
            }
            c @ 0x3f..=0x7e => {
                let bits = c - 0x3f;
                for bit in 0..6u32 {
                    if bits & (1 << bit) != 0 {
                        emit(x, band * 6 + bit, color);
                    }
                }
                x += 1;
                i += 1;
            }
            _ => i += 1, // whitespace / newlines / unknown
        }
    }
}

/// Rasterize a sixel DCS payload (`<params> q <data>`) into RGBA. `None` if it isn't a
/// sixel (the pre-`q` params must be numeric) or has no pixels / exceeds the caps.
fn parse_sixel(payload: &[u8]) -> Option<DecodedImage> {
    let qpos = payload.iter().position(|&b| b == b'q')?;
    if !payload[..qpos].iter().all(|&b| b.is_ascii_digit() || b == b';' || b == b' ') {
        return None; // e.g. DECRQSS `$q…` — not a sixel
    }
    let data = &payload[qpos + 1..];
    // Pass 1: extent.
    let (mut mx, mut my, mut any) = (0u32, 0u32, false);
    sixel_walk(data, |x, y, _| {
        any = true;
        mx = mx.max(x);
        my = my.max(y);
    });
    if !any {
        return None;
    }
    let (w, h) = (mx + 1, my + 1);
    if w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM || (w as usize) * (h as usize) > MAX_SIXEL_PIXELS {
        return None;
    }
    // Pass 2: rasterize (opaque where lit, transparent elsewhere).
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    sixel_walk(data, |x, y, c| {
        let idx = ((y * w + x) as usize) * 4;
        rgba[idx..idx + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
    });
    Some(DecodedImage { width: w, height: h, rgba })
}

/// Watches the stream for a DCS sixel (`ESC P <params> q … ST/BEL`) and returns the
/// completed payload. Runs beside the VT parser (which ignores DCS) and the DECRQSS
/// `DcsScanner`; `parse_sixel` rejects non-sixel DCS, so the two don't conflict.
#[derive(Default)]
struct SixelScanner {
    state: DcsState,
    buf: Vec<u8>,
    over: bool,
}

impl SixelScanner {
    fn new() -> Self {
        Self::default()
    }

    fn finish(&mut self) -> Option<Vec<u8>> {
        let out = (!self.over && !self.buf.is_empty()).then(|| std::mem::take(&mut self.buf));
        self.buf.clear();
        self.over = false;
        self.state = DcsState::Ground;
        out
    }

    /// Yields `(offset, payload)` for each completed sixel DCS, where `offset` is the index
    /// just past the terminator — where the pump advances the engine to before reading the
    /// cursor, so multiple sixels in one write anchor independently.
    fn feed(&mut self, bytes: &[u8]) -> Vec<(usize, Vec<u8>)> {
        let mut out = Vec::new();
        for (i, &b) in bytes.iter().enumerate() {
            match self.state {
                DcsState::Ground => {
                    if b == 0x1b {
                        self.state = DcsState::Esc;
                    }
                }
                DcsState::Esc => match b {
                    b'P' => {
                        self.state = DcsState::Dcs;
                        self.buf.clear();
                        self.over = false;
                    }
                    0x1b => {}
                    _ => self.state = DcsState::Ground,
                },
                DcsState::Dcs => match b {
                    0x07 => out.extend(self.finish().map(|p| (i + 1, p))),
                    0x1b => self.state = DcsState::EscInDcs,
                    _ => {
                        if self.buf.len() < MAX_SIXEL_BYTES {
                            self.buf.push(b);
                        } else {
                            self.over = true;
                        }
                    }
                },
                DcsState::EscInDcs => match b {
                    b'\\' => out.extend(self.finish().map(|p| (i + 1, p))),
                    _ => {
                        self.buf.clear();
                        self.state = if b == 0x1b { DcsState::Esc } else { DcsState::Ground };
                    }
                },
            }
        }
        out
    }
}

// --- Kitty graphics protocol (APC G, §6.4) -----------------------------------
// `ESC _ G <k=v,…> ; <base64 payload> ST`. alacritty ignores APC, so a parallel
// scanner accumulates chunked transmissions (m=1) and `parse_kitty` decodes the
// result into the shared image path. v1 handles immediate transmit+display (a=T).

const MAX_KITTY_BYTES: usize = 12 * 1024 * 1024; // in-flight APC accumulation cap

/// Value of control key `key` in a kitty `k=v,k=v` control string, if present.
fn kitty_key<'a>(control: &'a str, key: &str) -> Option<&'a str> {
    control.split(',').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k.trim() == key).then_some(v.trim())
    })
}

fn kitty_num(control: &str, key: &str) -> Option<u32> {
    kitty_key(control, key)?.parse().ok()
}

/// Signed control value — the kitty `z=` z-index is an `i32` (negative = under the text).
fn kitty_inum(control: &str, key: &str) -> Option<i32> {
    kitty_key(control, key)?.parse().ok()
}

/// Decode a kitty payload (base64 → RGBA) by **format**, enforcing the shared dimension/byte
/// caps. Formats: `f=100` PNG (default here), `f=32` raw RGBA, `f=24` raw RGB; raw needs the
/// pixel dimensions `s`×`v`. Format-only — the caller decides what the *action* means
/// (`a=T` transmit+display, `a=t` transmit-and-store for a later `a=p`).
fn decode_kitty_payload(control: &str, payload: &[u8]) -> Option<DecodedImage> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(payload).ok()?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }
    match kitty_key(control, "f").unwrap_or("100") {
        "100" => {
            let rgba = image::load_from_memory(&bytes).ok()?.to_rgba8();
            let (width, height) = rgba.dimensions();
            (width > 0 && height > 0 && width <= MAX_IMAGE_DIM && height <= MAX_IMAGE_DIM)
                .then(|| DecodedImage { width, height, rgba: rgba.into_raw() })
        }
        "32" | "24" => {
            let (w, h) = (kitty_num(control, "s")?, kitty_num(control, "v")?);
            if w == 0 || h == 0 || w > MAX_IMAGE_DIM || h > MAX_IMAGE_DIM {
                return None;
            }
            let px = (w as usize) * (h as usize);
            let rgba = if kitty_key(control, "f") == Some("24") {
                if bytes.len() < px * 3 {
                    return None;
                }
                bytes.chunks_exact(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect()
            } else {
                if bytes.len() < px * 4 {
                    return None;
                }
                bytes[..px * 4].to_vec()
            };
            Some(DecodedImage { width: w, height: h, rgba })
        }
        _ => None,
    }
}

/// Decode a kitty transmission that asks to **display immediately** (`a=T`). Thin gate over
/// [`decode_kitty_payload`]; `a=t` (store) / `a=p` (place) / `a=d` (delete) are handled by the
/// feed loop, not here.
fn parse_kitty(control: &str, payload: &[u8]) -> Option<DecodedImage> {
    (kitty_key(control, "a") == Some("T"))
        .then(|| decode_kitty_payload(control, payload))
        .flatten()
}

/// A kitty APC response (`ESC _ G i=<id>;OK ST`) so clients like `icat` don't block.
/// Sent only when the transmission carried an id and didn't ask to be quiet (`q=1|2`).
fn kitty_response(control: &str) -> Option<Vec<u8>> {
    let id = kitty_key(control, "i")?;
    if matches!(kitty_key(control, "q"), Some("1") | Some("2")) {
        return None;
    }
    Some(format!("\x1b_Gi={id};OK\x1b\\").into_bytes())
}

/// Watches the stream for kitty graphics APCs (`ESC _ G … ST/BEL`), accumulating chunked
/// transmissions (`m=1` … `m=0`) and yielding `(control, payload)` for completed images.
#[derive(Default)]
struct KittyScanner {
    state: DcsState, // reuses the same Ground/Esc/Body/EscInBody shape
    buf: Vec<u8>,
    over: bool,
    pending_control: Option<String>,
    pending_payload: Vec<u8>,
}

impl KittyScanner {
    fn new() -> Self {
        Self::default()
    }

    /// Process one completed APC body (the bytes between `ESC _` and `ST`). `pos` is the
    /// offset just past the terminator; a completed image is emitted at that offset (for a
    /// chunked image, the offset of its *final* chunk — where the whole image lands).
    fn complete(&mut self, pos: usize, out: &mut Vec<(usize, (String, Vec<u8>))>) {
        let buf = std::mem::take(&mut self.buf);
        self.state = DcsState::Ground;
        if self.over {
            self.over = false;
            self.pending_control = None;
            self.pending_payload.clear();
            return;
        }
        let Some(body) = buf.strip_prefix(b"G") else {
            return; // not a graphics APC
        };
        let (control, payload) = match body.iter().position(|&b| b == b';') {
            Some(i) => (String::from_utf8_lossy(&body[..i]).into_owned(), body[i + 1..].to_vec()),
            None => (String::from_utf8_lossy(body).into_owned(), Vec::new()),
        };
        let more = kitty_key(&control, "m") == Some("1");
        if self.pending_control.is_some() {
            self.pending_payload.extend_from_slice(&payload);
            if !more {
                let ctrl = self.pending_control.take().unwrap();
                out.push((pos, (ctrl, std::mem::take(&mut self.pending_payload))));
            }
        } else if more {
            self.pending_control = Some(control);
            self.pending_payload = payload;
        } else {
            out.push((pos, (control, payload)));
        }
    }

    /// Yields `(offset, (control, payload))` for each completed kitty APC, `offset` being the
    /// index just past the terminator — where the pump advances the engine to before placing,
    /// so multiple placements in one write anchor independently.
    fn feed(&mut self, bytes: &[u8]) -> Vec<(usize, (String, Vec<u8>))> {
        let mut out = Vec::new();
        for (i, &b) in bytes.iter().enumerate() {
            match self.state {
                DcsState::Ground => {
                    if b == 0x1b {
                        self.state = DcsState::Esc;
                    }
                }
                DcsState::Esc => match b {
                    b'_' => {
                        self.state = DcsState::Dcs;
                        self.buf.clear();
                        self.over = false;
                    }
                    0x1b => {}
                    _ => self.state = DcsState::Ground,
                },
                DcsState::Dcs => match b {
                    0x07 => self.complete(i + 1, &mut out),
                    0x1b => self.state = DcsState::EscInDcs,
                    _ => {
                        if self.buf.len() < MAX_KITTY_BYTES {
                            self.buf.push(b);
                        } else {
                            self.over = true;
                        }
                    }
                },
                DcsState::EscInDcs => match b {
                    b'\\' => self.complete(i + 1, &mut out),
                    _ => {
                        self.buf.clear();
                        self.state = if b == 0x1b { DcsState::Esc } else { DcsState::Ground };
                    }
                },
            }
        }
        out
    }
}

/// One decoded image placed on the grid. `anchor` is the screen line at insert time and
/// `base_history` the scrollback depth then; together they pin the image to its content
/// so it scrolls up with the text (see [`image_row`]). `id` keys the GPU texture.
struct PlacedImage {
    id: u64,
    kitty_id: Option<u32>, // kitty protocol image id (`i=`), for `a=d` delete-by-id
    anchor: i32,
    base_history: usize,
    col: usize,
    width: u32,           // source (texture) pixel dimensions
    height: u32,
    disp_cols: Option<u32>, // kitty `c=`/`r=` display size in cells (None → natural pixels)
    disp_rows: Option<u32>,
    z: i32,                 // kitty `z=` z-index: higher draws on top, negative draws under text
    rgba: Option<Vec<u8>>, // taken by the renderer on first upload
}

/// The visible grid row for an image: its content's stable position (`anchor` plus the
/// scrollback that existed at insert) mapped into the current view. As new output scrolls
/// in, `history` grows, so the image rides up with its text and eventually off the top.
fn image_row(anchor: i32, base_history: usize, history: usize, offset: i32) -> i32 {
    anchor - (history as i32 - base_history as i32) + offset
}

/// One image queued by the parser thread for the shared store this frame.
struct PendingImage {
    anchor: i32,
    base_history: usize,
    col: usize,
    kitty_id: Option<u32>,
    disp_cols: Option<u32>, // kitty `c=` — target width in cells (else natural)
    disp_rows: Option<u32>, // kitty `r=` — target height in cells (else natural)
    z: i32,                 // kitty `z=` z-index (0 for the OSC-1337/sixel paths)
    img: DecodedImage,
}

/// Display **pixel** size for an image given optional kitty `c`(cols)/`r`(rows) targets and
/// the cell metrics (spec §6.4 placement geometry). Both → the exact cell box; one → that
/// axis is fixed and the other follows the source aspect ratio; neither → natural size.
fn image_display_size(
    native: (u32, u32),
    cols: Option<u32>,
    rows: Option<u32>,
    cell_w: f32,
    line_h: f32,
) -> (f32, f32) {
    let (nw, nh) = (native.0.max(1) as f32, native.1.max(1) as f32);
    let w = match (cols, rows) {
        (Some(c), _) => c as f32 * cell_w,
        (None, Some(r)) => (r as f32 * line_h) * nw / nh, // aspect from the fixed height
        (None, None) => nw,
    };
    let h = match (cols, rows) {
        (_, Some(r)) => r as f32 * line_h,
        (Some(c), None) => (c as f32 * cell_w) * nh / nw, // aspect from the fixed width
        (None, None) => nh,
    };
    (w, h)
}

/// Stacking order for the current frame's images (kitty `z=`): stable-sorted by ascending
/// z, so a higher z-index draws on top; ties keep insertion order (which is ascending id —
/// matching kitty's "same z → increasing id"). Returns indices into the input so the caller
/// can also read each image's z (negative → drawn under the text). Pure, so it's unit-tested.
fn image_draw_order(zs: &[i32]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..zs.len()).collect();
    order.sort_by_key(|&i| zs[i]); // stable: equal z stays in insertion (ascending-id) order
    order
}

/// A `PendingImage` at natural size (no `c=`/`r=` scaling) — used by the OSC-1337/sixel
/// paths, the `--capture` demo, and tests.
fn pending_image(anchor: i32, base_history: usize, col: usize, kitty_id: Option<u32>, img: DecodedImage) -> PendingImage {
    PendingImage { anchor, base_history, col, kitty_id, disp_cols: None, disp_rows: None, z: 0, img }
}

/// Place a decoded image at the cursor: reserve vertical space (so following text flows
/// below) and queue it for the shared store, tagged with its kitty id and any `c=`/`r=`
/// display size. Shared by the `a=T` display and `a=p` place paths.
#[allow(clippy::too_many_arguments)]
fn place_kitty_image(
    g: &mut TermState,
    image_adds: &mut Vec<PendingImage>,
    kid: Option<u32>,
    disp_cols: Option<u32>,
    disp_rows: Option<u32>,
    z: i32,
    img: DecodedImage,
) {
    let cur = g.term.renderable_content().cursor.point;
    let (anchor, col) = (cur.line.0, cur.column.0);
    let base = g.term.grid().history_size();
    // Reserve `r=` rows when given (exact); otherwise fall back to the natural pixel height.
    let rows = disp_rows
        .map(|r| r as usize)
        .unwrap_or_else(|| (img.height as f32 / LINE_HEIGHT).ceil() as usize)
        .max(1);
    g.parser.advance(&mut g.term, "\r\n".repeat(rows).as_bytes());
    image_adds.push(PendingImage {
        anchor,
        base_history: base,
        col,
        kitty_id: kid,
        disp_cols,
        disp_rows,
        z,
        img,
    });
}

/// Where a placement sits, so a **relative** child (kitty `P=`/`H`/`V`) can be pinned to it.
#[derive(Clone, Copy)]
struct Placement {
    anchor: i32,
    col: usize,
    base_history: usize,
}

/// Find the most recent placement of kitty image `pid` — first among this write's pending
/// adds (a parent placed earlier in the same write), then the live store — so a relative
/// placement can anchor to it. `None` if that image was never placed (caller falls back).
fn find_placement(pid: u32, pending: &[PendingImage], store: &Mutex<ImageStore>) -> Option<Placement> {
    if let Some(p) = pending.iter().rev().find(|p| p.kitty_id == Some(pid)) {
        return Some(Placement { anchor: p.anchor, col: p.col, base_history: p.base_history });
    }
    let store = store.lock().ok()?;
    store
        .images
        .iter()
        .rev()
        .find(|im| im.kitty_id == Some(pid))
        .map(|im| Placement { anchor: im.anchor, col: im.col, base_history: im.base_history })
}

/// Queue a placement positioned relative to `parent` by the kitty `H`/`V` cell offsets — a
/// floating overlay pinned to the parent's content, so it neither reserves rows nor moves
/// the cursor (unlike [`place_kitty_image`]). Sharing the parent's `base_history` makes it
/// ride up and scroll with the parent.
#[allow(clippy::too_many_arguments)]
fn place_kitty_relative(
    image_adds: &mut Vec<PendingImage>,
    kid: Option<u32>,
    disp_cols: Option<u32>,
    disp_rows: Option<u32>,
    z: i32,
    parent: Placement,
    h: i32,
    v: i32,
    img: DecodedImage,
) {
    image_adds.push(PendingImage {
        anchor: parent.anchor + v,
        base_history: parent.base_history,
        col: (parent.col as i32 + h).max(0) as usize,
        kitty_id: kid,
        disp_cols,
        disp_rows,
        z,
        img,
    });
}

/// Place a kitty image: relative to a parent placement when `P=` names one (offset by the
/// `H`/`V` cells), else at the cursor. Fails safe to a normal cursor placement when the named
/// parent isn't found. Shared by the `a=T` display and `a=p` place paths.
#[allow(clippy::too_many_arguments)]
fn place_kitty(
    g: &mut TermState,
    image_adds: &mut Vec<PendingImage>,
    store: &Mutex<ImageStore>,
    control: &str,
    kid: Option<u32>,
    disp_cols: Option<u32>,
    disp_rows: Option<u32>,
    z: i32,
    img: DecodedImage,
) {
    if let Some(pid) = kitty_num(control, "P") {
        if let Some(parent) = find_placement(pid, image_adds, store) {
            let h = kitty_inum(control, "H").unwrap_or(0);
            let v = kitty_inum(control, "V").unwrap_or(0);
            place_kitty_relative(image_adds, kid, disp_cols, disp_rows, z, parent, h, v, img);
            return;
        }
    }
    place_kitty_image(g, image_adds, kid, disp_cols, disp_rows, z, img);
}

/// Live inline images, shared between the parser thread (adds) and the renderer
/// (uploads + composites). Capped at `MAX_IMAGES`, oldest evicted.
#[derive(Default)]
struct ImageStore {
    images: Vec<PlacedImage>,
    next_id: u64,
}

impl ImageStore {
    fn add(&mut self, p: PendingImage) {
        let id = self.next_id;
        self.next_id += 1;
        self.images.push(PlacedImage {
            id,
            kitty_id: p.kitty_id,
            anchor: p.anchor,
            base_history: p.base_history,
            col: p.col,
            width: p.img.width,
            height: p.img.height,
            disp_cols: p.disp_cols,
            disp_rows: p.disp_rows,
            z: p.z,
            rgba: Some(p.img.rgba),
        });
        if self.images.len() > MAX_IMAGES {
            self.images.remove(0);
        }
    }

    /// Apply a kitty `a=d` delete (spec §6.4). Supported selectors: `d=a`/`d=A` (or `d`
    /// absent) → **all** placements; `d=i`/`d=I` with `i=<id>` → placements with that kitty
    /// id. Other selectors (by cursor/number/position) are ignored. Returns whether anything
    /// was removed (so the caller can redraw). Delete-all clears every inline image
    /// regardless of source — an app clearing images wants the screen clear.
    fn delete_kitty(&mut self, control: &str) -> bool {
        let before = self.images.len();
        match kitty_key(control, "d").unwrap_or("a") {
            "a" | "A" => self.images.clear(),
            "i" | "I" => {
                if let Some(id) = kitty_num(control, "i") {
                    self.images.retain(|im| im.kitty_id != Some(id));
                }
            }
            _ => {}
        }
        self.images.len() != before
    }
}

/// Compute the DECRQCRA reply for `req` against the current grid.
fn compute_decrqcra<L: EventListener>(term: &Term<L>, req: &Decrqcra) -> Vec<u8> {
    let grid = term.grid();
    let (rows, cols) = (grid.screen_lines(), grid.columns());
    let top = req.top.map(|v| v as usize).unwrap_or(1).max(1);
    let left = req.left.map(|v| v as usize).unwrap_or(1).max(1);
    let bottom = req.bottom.map(|v| v as usize).unwrap_or(rows).min(rows);
    let right = req.right.map(|v| v as usize).unwrap_or(cols).min(cols);
    let mut sum: u32 = 0;
    for row in top..=bottom {
        for col in left..=right {
            let code = grid[Line((row - 1) as i32)][Column(col - 1)].c as u32;
            sum = sum.wrapping_add(if code == 0 { 0x20 } else { code });
        }
    }
    format!("\x1bP{}!~{:04X}\x1b\\", req.pid, sum & 0xffff).into_bytes()
}

// --- DECRQM permanently-reset modes (§17 conformance) ------------------------
// Modes esctest expects a DECRQM "permanently reset" (4) reply for: known to xterm but
// deliberately unavailable here. alacritty answers them as "not recognized" (0) because
// its mode enum doesn't list them; 4 is the correct reply for a terminal that knows the
// mode yet never sets it (what xterm does), so we rewrite 0 → 4 for exactly these. Keyed
// separately for ANSI (`CSI Ps $ y`) and DEC-private (`CSI ? Ps $ y`) — the numbers
// overlap across the two namespaces (e.g. ANSI 1 = GATM vs. DEC 1 = DECCKM).
const DECRQM_PERM_RESET_ANSI: &[u16] = &[
    1,  // GATM
    5,  // SRTM
    7,  // VEM
    10, // HEM
    11, // PUM
    13, // FEAM
    14, // FETM
    15, // MATM
    16, // TTM
    17, // SATM
    18, // TSM
    19, // EBM
];
const DECRQM_PERM_RESET_DEC: &[u16] = &[60]; // DECHCCM

// Modifiable modes esctest toggles + queries but `alacritty_terminal` doesn't track for
// DECRQM: it reports "not recognized" (0) regardless of SM/RM/DECSET/DECRESET. We shadow
// their set/reset state (from the toggle sequences) and rewrite the DECRQM reply to it.
const DECRQM_MOD_ANSI: &[u16] = &[2, 12]; // KAM, SRM
const DECRQM_MOD_DEC: &[u16] = &[
    3,  // DECCOLM
    4,  // DECSCLM
    5,  // DECSCNM
    18, // DECPFF
    19, // DECPEX
    42, // DECNRCM
    66, // DECNKM
    67, // DECBKM
    69, // DECLRMM
];

/// True if `mode` in the given namespace is one we shadow for DECRQM.
fn decrqm_modifiable_mode(dec: bool, mode: u16) -> bool {
    if dec { DECRQM_MOD_DEC } else { DECRQM_MOD_ANSI }.contains(&mode)
}

/// Rewrite an alacritty DECRQM reply (`CSI [?] Ps ; St $ y`) for a shadowed modifiable
/// mode to our tracked set/reset state (1 = set, 2 = reset; default reset when untoggled),
/// since the engine can't report these. `None` for replies we don't override.
fn decrqm_modifiable(
    bytes: &[u8],
    shadow: &std::collections::HashMap<(bool, u16), bool>,
) -> Option<Vec<u8>> {
    let inner = bytes.strip_prefix(b"\x1b[")?.strip_suffix(b"$y")?;
    let (dec, nums) = match inner.strip_prefix(b"?") {
        Some(rest) => (true, rest),
        None => (false, inner),
    };
    let (mode_s, _state) = std::str::from_utf8(nums).ok()?.split_once(';')?;
    let mode: u16 = mode_s.parse().ok()?;
    if !decrqm_modifiable_mode(dec, mode) {
        return None;
    }
    let state = if shadow.get(&(dec, mode)).copied().unwrap_or(false) { 1 } else { 2 };
    Some(format!("\x1b[{}{};{}$y", if dec { "?" } else { "" }, mode, state).into_bytes())
}

/// If `bytes` is an alacritty DECRQM reply (`CSI [?] Ps ; Ps2 $ y`) reporting a
/// permanently-reset mode as "not recognized" (state 0), return the corrected reply
/// with state 4. Returns `None` for non-DECRQM replies and modes we don't override, so
/// they pass through untouched.
fn decrqm_perm_reset(bytes: &[u8]) -> Option<Vec<u8>> {
    let inner = bytes.strip_prefix(b"\x1b[")?.strip_suffix(b"$y")?;
    let (dec, nums) = match inner.strip_prefix(b"?") {
        Some(rest) => (true, rest),
        None => (false, inner),
    };
    let (mode, state) = std::str::from_utf8(nums).ok()?.split_once(';')?;
    if state != "0" {
        return None;
    }
    let mode: u16 = mode.parse().ok()?;
    let list = if dec { DECRQM_PERM_RESET_DEC } else { DECRQM_PERM_RESET_ANSI };
    list.contains(&mode)
        .then(|| format!("\x1b[{}{};4$y", if dec { "?" } else { "" }, mode).into_bytes())
}

/// Build the reply to a DECDSR device-status query (`CSI ? Ps [; Pid] n`), or `None`
/// for a report we don't answer. vte only dispatches the non-private DSR, so these go
/// unanswered by the engine; the fixed values are the legal "feature absent" reports
/// (no printer, keyboard = North American, no locator, 0 macro space, …) and are what
/// esctest accepts. DECXCPR (6) reports the live cursor; the terminal presents as VT
/// level 2 (DA2 type 0), so it omits the page parameter. DECCKSR (63) echoes the Pid.
fn decdsr_reply(ps: u16, pid: Option<u16>, cur_row: u16, cur_col: u16) -> Option<Vec<u8>> {
    let s = match ps {
        6 => format!("\x1b[?{cur_row};{cur_col}R"), // DECXCPR (no page at VT level 2)
        15 => "\x1b[?13n".to_string(),              // printer port: no printer
        25 => "\x1b[?20n".to_string(),              // UDK: unlocked
        26 => "\x1b[?27;1n".to_string(),            // keyboard: North American (2 params)
        55 => "\x1b[?50n".to_string(),              // locator status: no locator
        56 => "\x1b[?57;0n".to_string(),            // locator type: unknown
        62 => "\x1b[0*{".to_string(),               // macro space: 0 (note: no ? prefix)
        63 => format!("\x1bP{}!~0000\x1b\\", pid.unwrap_or(0)), // macro checksum: 0
        75 => "\x1b[?70n".to_string(),              // data integrity: ready, no errors
        85 => "\x1b[?83n".to_string(),              // sessions: not multi-session
        _ => return None,
    };
    Some(s.into_bytes())
}

/// Build the reply to an XTWINOPS size/state **report** query (`CSI 11/13/14/15/16/19
/// t`) from the live grid (`cols`×`rows`) and the fixed pixel metrics. The engine drops
/// these, so we answer them here (§17). Formats match xterm / esctest's `escutil`:
///   11 → `CSI 1 t` (not iconified)   13 → `CSI 3 ; x ; y t` (window position)
///   14 → `CSI 4 ; h ; w t` (text-area px)   15 → `CSI 5 ; h ; w t` (screen px)
///   16 → `CSI 6 ; h ; w t` (cell px)   19 → `CSI 9 ; rows ; cols t` (screen chars)
fn winop_report(op: u16, cols: u16, rows: u16) -> Vec<u8> {
    let (cw, ch) = (CELL_W_PX as u32, CELL_H_PX as u32);
    let s = match op {
        11 => "\x1b[1t".to_string(),
        13 => "\x1b[3;0;0t".to_string(),
        14 => format!("\x1b[4;{};{}t", rows as u32 * ch, cols as u32 * cw),
        15 => format!("\x1b[5;{};{}t", DISPLAY_H_PX, DISPLAY_W_PX),
        16 => format!("\x1b[6;{};{}t", CELL_H_PX, CELL_W_PX),
        19 => format!("\x1b[9;{};{}t", DISPLAY_ROWS, DISPLAY_COLS),
        _ => return Vec::new(),
    };
    s.into_bytes()
}

struct TermState {
    parser: Processor,
    term: Term<EventProxy>,
    decrqcra: DecrqcraScanner,
    image_scanner: ImageScanner,
    sixel: SixelScanner,
    kitty: KittyScanner,
    kitty_images: std::collections::HashMap<u32, DecodedImage>, // transmitted, for `a=p`
    dcs: DcsScanner,
    /// Shadow set/reset state for modifiable modes the engine can't report via DECRQM.
    decrqm_shadow: std::collections::HashMap<(bool, u16), bool>,
    /// Cursor grid position captured at the last `OSC 133;B` (command-start): `(line, col)`
    /// in alacritty grid coordinates. `None` when not at an integrated prompt. Lets the
    /// preview/man read the exact command without a prompt-glyph heuristic.
    cmd_start: Option<(i32, usize)>,
    /// Kitty keyboard protocol mode stack (the VT engine doesn't parse the `… u` sequences).
    /// The current flags are the top; empty = disabled. Bit 0b1 = disambiguate escape codes.
    kitty_kbd_stack: Vec<u8>,
}

#[derive(Debug)]
enum UserEvent {
    Redraw,
    SessionExit { id: u64, detail: String },
    ConfigReload,
    CursorBlink,
    /// A background `man` render finished (`None` = no page / invalid command).
    ManReady { cmd: String, lines: Option<Vec<String>> },
    /// A debounced command preview finished; `gen` guards against stale results.
    PreviewReady { gen: u64, line: String, ran: bool, text: String },
    /// A background AI command-suggestion call finished; `gen` drops stale replies.
    AiReady { gen: u64, result: Result<sampa_ai::Suggestion, String> },
    /// A background AI command-explanation call finished; `gen` drops stale replies.
    AiExplainReady { gen: u64, command: String, result: Result<String, String> },
    /// A background AI screenshot-analysis call finished; `gen` drops stale replies.
    AiAnalyzeReady { gen: u64, result: Result<String, String> },
    /// A URL preview came back: `Ok((final_url, card_text))` or an error message.
    UrlPreviewReady { gen: u64, result: Result<(String, String), String> },
    /// A background `du` scan finished (or failed); `gen` drops stale replies.
    DuReady { gen: u64, result: Result<DuNode, String> },
    /// A running `du` scan's tree so far, posted every `DU_PROGRESS_MS` so the view fills
    /// in instead of waiting for the whole walk; `gen` drops stale replies.
    DuProgress { gen: u64, tree: DuNode, dirs: usize },
    /// A `du` scan hit `DU_TIMEOUT_SECS` with rows already in hand: the partial tree is
    /// kept and `note` says so, rather than throwing away a nearly-complete scan.
    DuTruncated { gen: u64, tree: DuNode, dirs: usize, note: String },
    /// A background `df` run finished (or failed/timed out); `gen` drops stale replies.
    DfReady { gen: u64, result: Result<Vec<FsUsage>, String> },
    /// A background `ping` run finished (or failed/timed out); `gen` drops stale replies.
    PingReady { gen: u64, result: Result<PingReport, String> },
    /// An AccessKit adapter event (tree request / action / deactivation).
    AccessKit(accesskit_winit::Event),
}

/// The AI overlay's state machine (spec-ai-overlay.md §3). Only one is live at a time.
#[derive(Clone, Debug)]
enum AiState {
    /// Typing the natural-language prompt; Enter submits (gated).
    Editing,
    /// A request is in flight on a background thread.
    Pending,
    /// A suggestion came back; Enter inserts `command` at the prompt.
    Result { command: String, explanation: String },
    /// A command explanation came back (read-only — nothing to insert or run). `c` copies
    /// the explanation; Esc closes.
    Explanation { command: String, text: String },
    /// A URL unfurl came back (read-only). `url` is the final (post-redirect) URL, `text` the
    /// formatted card. `c` copies the text; Esc closes.
    UrlPreview { url: String, text: String },
    /// The call was gated off, missing a key, or failed. Enter returns to Editing.
    Error(String),
}

impl From<accesskit_winit::Event> for UserEvent {
    fn from(e: accesskit_winit::Event) -> Self {
        UserEvent::AccessKit(e)
    }
}

/// One terminal tab: its VT state, PTY, image layer, and per-tab UI-event channel.
/// `App` keeps Arc-clones of the active session's `state`/`pty`/`images` so existing
/// call sites stay unchanged; those are re-pointed on switch.
struct Session {
    id: u64,
    state: Arc<Mutex<TermState>>,
    pty: Arc<Mutex<PtyHandle>>,
    images: Arc<Mutex<ImageStore>>,
    app_rx: Receiver<AppEvent>,
    title: String,
}

/// Resident set size in KiB from `/proc/self/statm` (Linux) — a coarse memory figure for the
/// `--bench` trend line. `None` if the file can't be read or parsed.
fn rss_kb() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(resident_pages * 4) // resident pages × 4 KiB page
}

/// Build a **deterministic** ~`target`-byte workload representative of real terminal output:
/// plain text, `ls --color`-style SGR runs, log lines, a compiler error, and mixed-width
/// UTF-8 (accents / CJK / emoji). No RNG, so `--bench` numbers are reproducible.
fn bench_workload(target: usize) -> Vec<u8> {
    const TEMPLATES: [&str; 6] = [
        "the quick brown fox jumps over the lazy dog 0123456789\n",
        "\x1b[32m✔\x1b[0m \x1b[1mbuild\x1b[0m compiled \x1b[33munit\x1b[0m in \x1b[36m1.23s\x1b[0m\n",
        "\x1b[31merror\x1b[0m[E0502]: cannot borrow `x` as mutable — line 42\n",
        "2026-08-15T20:00:00Z INFO  request id=abc123 status=200 dur=12ms path=/api/v1/x\n",
        "café tä 一二三 emoji 🚀 mixed-width column test │ padding │ end of the row\n",
        "\x1b[38;5;208m██\x1b[38;5;39m██\x1b[38;5;120m██\x1b[0m gradient swatches 0xDEADBEEF cols\n",
    ];
    let mut out = Vec::with_capacity(target + 128);
    let mut i = 0usize;
    // Append whole templates (never split a UTF-8/escape sequence) until we reach target.
    while out.len() < target {
        out.extend_from_slice(TEMPLATES[i % TEMPLATES.len()].as_bytes());
        i += 1;
    }
    out
}

/// Percent change of a `--bench` throughput vs an earlier run's baseline, and whether it is a
/// **regression** past `BENCH_REGRESSION_PCT`. Pure, so the CI trend verdict is unit-tested;
/// the comparison is only meaningful run-to-run on the *same* hardware class (CI vs CI).
const BENCH_REGRESSION_PCT: f64 = 10.0;
fn bench_trend(baseline_mib_s: f64, current_mib_s: f64) -> (f64, bool) {
    if baseline_mib_s <= 0.0 {
        return (0.0, false); // no usable baseline → never flag
    }
    let pct = (current_mib_s - baseline_mib_s) / baseline_mib_s * 100.0;
    (pct, pct < -BENCH_REGRESSION_PCT)
}

/// One-line trend verdict for the CI Summary (and stdout): the signed %Δ vs `baseline` with a
/// `✓`/`⚠` marker. `⚠` is advisory — the bench job never gates on it.
fn bench_trend_line(baseline_mib_s: f64, current_mib_s: f64) -> String {
    let (pct, regressed) = bench_trend(baseline_mib_s, current_mib_s);
    let mark = if regressed { "⚠ regression (advisory)" } else { "✓ within noise" };
    format!("  trend:      {baseline_mib_s:.0} MiB/s baseline → {current_mib_s:.0} MiB/s ({pct:+.1}%) {mark}")
}

/// `--bench [MiB] [--baseline <MiB/s>] [--out <file>]`: measure **VT ingest throughput** — the
/// parse-and-grid hot path (`Processor::advance` into `Term`), i.e. the "cat a big file"
/// ceiling *minus* GPU present. Feeds a representative workload in 64 KiB chunks (like the real
/// reader thread) through an 80×24 grid with a 100k-line scrollback, then reports MiB/s,
/// lines/s, and the RSS delta. With `--baseline` it also prints a %Δ trend line vs an earlier
/// run; with `--out` it writes the metrics as one JSON line (the CI trend artifact).
fn bench(mb: usize, baseline: Option<f64>, out: Option<&std::path::Path>) -> Result<()> {
    let (cols, rows) = (80u16, 24u16);
    let payload = bench_workload(mb * 1024 * 1024);
    let lines = payload.iter().filter(|&&b| b == b'\n').count();
    let mut parser: Processor = Processor::new();
    let mut term = Term::new(
        TermConfig { scrolling_history: 100_000, ..TermConfig::default() },
        &TermSize::new(cols as usize, rows as usize),
        VoidListener,
    );

    let rss_before = rss_kb();
    let start = std::time::Instant::now();
    for chunk in payload.chunks(64 * 1024) {
        parser.advance(&mut term, chunk);
    }
    let elapsed = start.elapsed();
    let rss_after = rss_kb();

    let secs = elapsed.as_secs_f64();
    let actual_mib = payload.len() as f64 / (1024.0 * 1024.0);
    let mib_per_s = actual_mib / secs;
    let lines_per_s = lines as f64 / secs;
    let rss_kib = match (rss_before, rss_after) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a)),
        _ => None,
    };
    println!("sampa2 --bench — VT ingest (parse + grid, no GPU present)");
    println!("  workload:   {actual_mib:.1} MiB · {lines} lines · {cols}×{rows} grid · 100k scrollback");
    println!("  elapsed:    {secs:.3} s");
    println!("  throughput: {mib_per_s:.0} MiB/s · {lines_per_s:.0} lines/s");
    if let Some(kib) = rss_kib {
        println!("  RSS delta:  {kib} KiB (parser + grid + scrollback)");
    }
    // Trend vs an earlier run's throughput (CI passes the previous run's baseline).
    if let Some(base) = baseline {
        println!("{}", bench_trend_line(base, mib_per_s));
    }
    // Machine-readable metrics for the CI trend artifact (one JSON line).
    if let Some(path) = out {
        let json = format!(
            "{{\"mib_per_s\":{mib_per_s:.1},\"lines_per_s\":{lines_per_s:.0},\"rss_kib\":{},\"mib\":{actual_mib:.1},\"secs\":{secs:.3}}}\n",
            rss_kib.map(|k| k.to_string()).unwrap_or_else(|| "null".into()),
        );
        std::fs::write(path, json)?;
    }
    Ok(())
}

/// The opt-in shell-integration snippet for `shell` (`zsh` / `bash`), embedded from
/// `shell-integration/` so the binary is self-contained. Emits OSC 7 (cwd) + OSC 133 prompt
/// marks; a no-op outside Sampa. `None` for an unsupported shell.
fn shell_integration(shell: &str) -> Option<&'static str> {
    match shell {
        "zsh" => Some(include_str!("../../../shell-integration/sampa.zsh")),
        "bash" => Some(include_str!("../../../shell-integration/sampa.bash")),
        _ => None,
    }
}

/// The lines a new window shows above its shell's first prompt: where to find the
/// command-line options and the how-to-use guide (the same two commands the guide's MORE
/// section ends with), then the running version as `--version` prints it. Raw VT bytes
/// for the grid, so lines end in `\r\n` — there is no tty to translate `\n` — and a blank
/// line separates them from the prompt.
fn startup_hint() -> String {
    let rows = [("sampa2 --help", "Command-line options"), ("sampa2 help", "How to use this terminal")];
    let w = rows.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    let mut out = String::new();
    for (k, v) in rows {
        out.push_str(&format!("  {k:<w$}  {v}\r\n"));
    }
    out.push_str(concat!("  sampa2 ", env!("CARGO_PKG_VERSION"), "\r\n\r\n"));
    out
}

/// Environment the terminal adds for its shell (beyond pty-core's TERM/TERM_PROGRAM):
/// `SAMPA2_BIN`, this binary's path, so the shell integration's `help` and option
/// completion (`$SAMPA2_BIN help`, `$SAMPA2_BIN --complete-options`) work without `sampa2`
/// being on `$PATH` (a dev build, an AppImage). Inside an AppImage it is the AppImage itself
/// (`$APPIMAGE`), not the mount-relative inner binary.
fn shell_env() -> Vec<(String, String)> {
    let bin = std::env::var("APPIMAGE")
        .ok()
        .filter(|p| !p.is_empty())
        .or_else(|| std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()));
    bin.map(|b| vec![("SAMPA2_BIN".to_string(), b)]).unwrap_or_default()
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--smoke") {
        return smoke::run();
    }
    if let Some(i) = args.iter().position(|a| a == "--capture") {
        let path = args.get(i + 1).map(String::as_str).unwrap_or("sampa.png");
        return capture(path);
    }
    if let Some(i) = args.iter().position(|a| a == "--bench") {
        let mb = args.get(i + 1).and_then(|s| s.parse::<usize>().ok()).unwrap_or(50);
        let flag_val = |name: &str| {
            args.iter().position(|a| a == name).and_then(|j| args.get(j + 1)).cloned()
        };
        let baseline = flag_val("--baseline").and_then(|s| s.parse::<f64>().ok());
        let out = flag_val("--out");
        return bench(mb, baseline, out.as_deref().map(std::path::Path::new));
    }
    // List a command's options (from its man page) for the shell integration's fallback
    // completer — Tab after `-` on a command the shell has no completion for.
    if let Some(i) = args.iter().position(|a| a == "--complete-options") {
        std::process::exit(complete_options::run(&args[i + 1..]));
    }
    // Print the opt-in shell-integration snippet (OSC 7 cwd + OSC 133 prompt marks) for
    // `eval "$(sampa2 --shell-integration zsh)"`, so the man/preview/palette get exact
    // command boundaries. `--shell-integration` alone lists the supported shells.
    if let Some(i) = args.iter().position(|a| a == "--shell-integration") {
        return match args.get(i + 1).map(String::as_str) {
            Some(shell) => match shell_integration(shell) {
                Some(script) => {
                    print!("{script}");
                    Ok(())
                }
                None => {
                    eprintln!("sampa2: unknown shell {shell:?} (supported: zsh, bash)");
                    std::process::exit(2);
                }
            },
            None => {
                eprintln!("usage: sampa2 --shell-integration <zsh|bash>");
                std::process::exit(2);
            }
        };
    }

    // `sampa2 help` prints the how-to-use guide (shortcuts from the live config), and
    // `sampa2 help credits` the third-party software Sampa is built on. Only as the first
    // argument, so `sampa2 -e man help` still runs `man help`.
    if args.get(1).map(String::as_str) == Some("help") {
        use std::io::IsTerminal as _;
        let bold = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        match args.get(2).map(String::as_str) {
            None => {
                let path = config_path();
                let config = path.as_deref().map(|p| (p, p.exists()));
                print!("{}", usage_guide(&Keybindings::load(), config, bold));
            }
            Some("credits") => print!("{}", credits::credits(bold)),
            Some(topic) => {
                eprintln!("sampa2: no help topic {topic:?} (try: sampa2 help, sampa2 help credits)");
                std::process::exit(2);
            }
        }
        return Ok(());
    }

    // Full CLI (§12.2) via the shared, tested `sampa-cli` parser: -e/-- CMD…,
    // --working-directory/-w, --title/-T, --class, --config, --hold, --login/-l.
    let cli = sampa_cli::parse(&args[1..]);
    if cli.help {
        print!("{}", sampa_cli::HELP);
        return Ok(());
    }
    if cli.version {
        println!("sampa2 {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    for w in &cli.warnings {
        eprintln!("sampa2: {w}");
    }
    if let Some(path) = &cli.config {
        let _ = CONFIG_OVERRIDE.set(std::path::PathBuf::from(path));
    }
    let win_title = cli.title.clone().unwrap_or_else(|| "Sampa (native)".to_string());
    let wm_class = cli.class.clone().unwrap_or_else(|| "sampa2".to_string());
    let cwd = cli.working_directory.clone();
    let hold = cli.hold;
    // Run the given command instead of the shell; else $SHELL, with `-l` for --login.
    let (shell, shell_args, hint) = match cli.exec.clone() {
        Some(mut c) if !c.is_empty() => (c.remove(0), c, false),
        _ => {
            let sh = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
            (sh, if cli.login { vec!["-l".to_string()] } else { vec![] }, true)
        }
    };

    // Load config (default path if present, else built-in defaults) — drives fonts,
    // colors, and scrollback (§11).
    let cfg = load_config();
    let theme = theme_from(&cfg.colors);
    let font_size = cfg.font.size.clamp(6.0, 72.0);
    let font_family = primary_family(&cfg.font.family);
    let cursor_style = cfg.cursor.style;
    let blink = cfg.cursor.blink;

    let (cols, rows) = (80u16, 24u16);
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();

    // The first tab, from the CLI shell/args/cwd. Its pump thread starts inside. A shell
    // (not an `-e` command) opens under the startup hint.
    let session = spawn_session(0, &proxy, cols, rows, &cfg, shell, shell_args, cwd, hint)?;
    let state = Arc::clone(&session.state);
    let pty = Arc::clone(&session.pty);
    let images = Arc::clone(&session.images);
    let sessions = vec![session];

    // Watch the config file (mtime poll) and wake the loop on change → live reload.
    if let Some(path) = config_path() {
        let watch_proxy = proxy.clone();
        thread::spawn(move || {
            let mtime = || std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            let mut last = mtime();
            loop {
                std::thread::sleep(std::time::Duration::from_millis(1000));
                let cur = mtime();
                if cur != last {
                    last = cur;
                    if watch_proxy.send_event(UserEvent::ConfigReload).is_err() {
                        break; // event loop gone
                    }
                }
            }
        });
    }

    // Cursor blink tick (~530ms). Always runs; App ignores it when blink is off.
    {
        let blink_proxy = proxy.clone();
        thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_millis(530));
            if blink_proxy.send_event(UserEvent::CursorBlink).is_err() {
                break;
            }
        });
    }

    let badge_proxy = proxy.clone();
    let badges = FolderBadges::new(move || {
        let _ = badge_proxy.send_event(UserEvent::Redraw);
    });

    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App {
        sessions,
        active: 0,
        layout: Layout::Leaf(0),
        focus: 0,
        div_drag: None,
        next_id: 1,
        proxy,
        state,
        pty,
        cols,
        rows,
        window: None,
        gfx: None,
        a11y: None,
        modifiers: ModifiersState::empty(),
        dumped: false,
        mouse_col: 0,
        mouse_row: 0,
        mouse_px: 0.0,
        tab_drag: None,
        mouse_py: 0.0,
        left_down: false,
        last_click: None,
        click_count: 0,
        clipboard: arboard::Clipboard::new().ok(),
        osc52_policy: match std::env::var("SAMPA_OSC52").as_deref() {
            Ok("allow") => Osc52Policy::Allow,
            Ok("deny") => Osc52Policy::Deny,
            _ => Osc52Policy::Ask,
        },
        osc52_session_allow: false,
        osc52_prompt: None,
        link_confirm: None,
        paste_confirm: None,
        link_hover: false,
        hovered_link: None,
        title: win_title,
        class: wm_class,
        hold,
        held: false,
        images,
        theme,
        font_size,
        font_size_base: font_size,
        font_family,
        cursor_style,
        ligatures: cfg.font.ligatures,
        opacity: load_opacity(),
        cursor_on: true,
        blink,
        help_on: false,
        keys: Keybindings::load_and_report(),
        preedit: String::new(),
        preedit_cursor: None,
        bell_until: None,
        toast: None,
        search_on: false,
        search_query: String::new(),
        search_matches: Vec::new(),
        search_idx: 0,
        palette_on: false,
        palette_query: String::new(),
        palette_all: Vec::new(),
        palette_filtered: Vec::new(),
        palette_idx: 0,
        palette_frecency: PaletteFrecency::path()
            .map(|p| PaletteFrecency::load(&p))
            .unwrap_or_default(),
        man_on: false,
        man_cmd: String::new(),
        man_lines: Vec::new(),
        man_scroll: 0,
        man_loading: false,
        man_query: String::new(),
        man_searching: false,
        preview_on: false,
        preview_text: String::new(),
        preview_ran: false,
        preview_scroll: 0,
        preview_line: String::new(),
        preview_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        ps_on: false,
        ps_view: None,
        ps_scroll: 0,
        ps_level: Level::Quiet,
        ps_sort: PsSort::Order,
        ps_groups: Vec::new(),
        ps_collapsed: Vec::new(),
        ps_desc: std::collections::HashMap::new(),
        ps_sel: 0,
        ps_detail: None,
        ps_filter: String::new(),
        ps_filter_editing: false,
        badges_on: load_folder_badges(),
        badges,
        ps_inplace: false,
        cd_on: false,
        cd_root: String::new(),
        cd_nodes: Vec::new(),
        cd_sel: 0,
        du_on: false,
        du_root: None,
        du_zoom: Vec::new(),
        du_boxes: Vec::new(),
        du_rings: false,
        du_arcs: Vec::new(),
        du_hover: None,
        du_focus: None,
        du_hub: None,
        du_msg: None,
        du_scanning: None,
        du_note: None,
        du_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        free_on: false,
        free_info: None,
        free_msg: None,
        df_on: false,
        df_rows: None,
        df_msg: None,
        df_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        ping_on: false,
        ping_report: None,
        ping_msg: None,
        ping_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        load_on: false,
        load_info: None,
        load_cores: 1,
        load_msg: None,
        net_on: false,
        net_conns: None,
        net_msg: None,
        git_on: false,
        git_status: None,
        git_msg: None,
        ai_on: false,
        ai_query: String::new(),
        ai_state: AiState::Editing,
        ai_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        pending_analyze: None,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}

/// Create a tab: channels, VT state (with config palette + scrollback), PTY, image
/// layer, and a per-session reader→VT pump thread. Returns the `Session` handle. With
/// `hint`, the grid starts with [`startup_hint`] above where the shell's first prompt lands.
#[allow(clippy::too_many_arguments)]
fn spawn_session(
    id: u64,
    proxy: &winit::event_loop::EventLoopProxy<UserEvent>,
    cols: u16,
    rows: u16,
    cfg: &sampa_config::Config,
    shell: String,
    args: Vec<String>,
    cwd: Option<String>,
    hint: bool,
) -> Result<Session> {
    let (app_tx, app_rx) = channel();
    let (reply_tx, reply_rx) = channel::<Reply>();
    let mut parser = Processor::new();
    let mut term = Term::new(
        alacritty_terminal::term::Config {
            scrolling_history: cfg.scrollback.lines as usize,
            // Seed the cursor shape from config so `term.cursor_style()` starts there; DECSCUSR
            // (e.g. vim insert mode) overrides it live, and the renderer reads the effective shape.
            default_cursor_style: seed_cursor_style(cfg.cursor.style, cfg.cursor.blink),
            ..TermConfig::default()
        },
        &TermSize::new(cols as usize, rows as usize),
        EventProxy { reply_tx, app_tx },
    );
    parser.advance(&mut term, &color_setup(&cfg.colors));
    if hint {
        // Written straight into the grid before the PTY exists, so it always precedes the
        // shell's output; it scrolls away like any other line.
        parser.advance(&mut term, startup_hint().as_bytes());
    }
    let state = Arc::new(Mutex::new(TermState {
        parser,
        term,
        decrqcra: DecrqcraScanner::new(),
        image_scanner: ImageScanner::new(),
        sixel: SixelScanner::new(),
        kitty: KittyScanner::new(),
        kitty_images: std::collections::HashMap::new(),
        dcs: DcsScanner::new(),
        decrqm_shadow: std::collections::HashMap::new(),
        cmd_start: None,
        kitty_kbd_stack: Vec::new(),
    }));
    let images = Arc::new(Mutex::new(ImageStore::default()));
    let (tx, rx) = channel();
    // Tell the shell where this binary is (SAMPA2_BIN), for the shell integration's `help`
    // and option completion.
    let pty = Arc::new(Mutex::new(spawn(
        SpawnConfig { shell, args, cwd, cols, rows, env: shell_env() },
        tx,
    )?));
    thread::spawn({
        let (state, pty, images, proxy) =
            (Arc::clone(&state), Arc::clone(&pty), Arc::clone(&images), proxy.clone());
        move || pump(rx, state, proxy, reply_rx, pty, images, id)
    });
    Ok(Session { id, state, pty, images, app_rx, title: "shell".to_string() })
}

/// One out-of-band event the VT engine leaves unhandled, tagged with the byte offset it
/// occurs at within a PTY chunk. Merged across the control-sequence scanner (DECRQCRA et
/// al.) and the three image scanners so the engine can be advanced to each in stream order.
enum StreamEvent {
    /// A control sequence alacritty ignores (checksum request, soft reset, resize, …).
    Ctrl(ScanEvent),
    /// An iTerm2 OSC-1337 inline image (raw payload).
    ItermImage(Vec<u8>),
    /// A sixel DCS image (raw payload).
    Sixel(Vec<u8>),
    /// A kitty graphics APC (control string, base64 payload).
    Kitty(String, Vec<u8>),
}

/// Everything one PTY chunk produces that the pump must apply after releasing the state
/// lock: replies to write back, images to add, kitty deletes, and a pending PTY resize.
#[derive(Default)]
struct ChunkOutput {
    replies: Vec<Vec<u8>>,
    image_adds: Vec<PendingImage>,
    kitty_deletes: Vec<String>,
    pty_resize: Option<(u16, u16)>,
}

/// Advance the VT engine through one PTY `bytes` chunk, interleaving the out-of-band
/// scanners so each is handled at its exact byte offset. Control sequences (DECRQCRA,
/// resize, …) and the three image protocols (iTerm2/sixel/kitty) all read the *live*
/// cursor/grid where their sequence actually sits in the stream — so several images in a
/// single write anchor independently rather than all landing at the chunk's final cursor.
fn process_chunk(
    g: &mut TermState,
    bytes: &[u8],
    reply_rx: &Receiver<Reply>,
    store: &Mutex<ImageStore>,
) -> ChunkOutput {
    let mut out = ChunkOutput::default();
    let replies = &mut out.replies;
    // Kitty acks are collected here and appended after the DECRQSS replies below, preserving
    // the original reply order (control/DA/DSR/checksum, then DECRQSS, then kitty acks) even
    // though placement is now interleaved with parsing.
    let mut kitty_acks: Vec<Vec<u8>> = Vec::new();

    // Merge every scanner's events into one offset-ordered timeline. Each `(offset, event)`
    // marks a point the engine must be advanced up to before the event is acted on; the
    // scanners are pure over the bytes, so they can run up-front in any order.
    let mut timeline: Vec<(usize, StreamEvent)> = Vec::new();
    timeline.extend(g.decrqcra.feed(bytes).into_iter().map(|(p, e)| (p, StreamEvent::Ctrl(e))));
    timeline.extend(
        g.image_scanner.feed(bytes).into_iter().map(|(p, pl)| (p, StreamEvent::ItermImage(pl))),
    );
    timeline.extend(g.sixel.feed(bytes).into_iter().map(|(p, pl)| (p, StreamEvent::Sixel(pl))));
    timeline.extend(
        g.kitty.feed(bytes).into_iter().map(|(p, (c, pl))| (p, StreamEvent::Kitty(c, pl))),
    );
    // Stable sort by offset: the (rare, benign) tie between a control event and an image at
    // the same offset keeps the control event first, matching the extend order above.
    timeline.sort_by_key(|(p, _)| *p);

    let mut cursor = 0;
    for (pos, ev) in timeline {
        g.parser.advance(&mut g.term, &bytes[cursor..pos]);
        cursor = pos;
        match ev {
            StreamEvent::Ctrl(ScanEvent::Decrqcra(req)) => {
                // DA/DSR/color replies queued so far, then the checksum.
                replies.extend(reply_rx.try_iter().map(|r| resolve_reply(r, &g.term)));
                replies.push(compute_decrqcra(&g.term, &req));
            }
            // alacritty ignores DECSTR — apply the soft reset ourselves.
            StreamEvent::Ctrl(ScanEvent::Decstr) => g.parser.advance(&mut g.term, DECSTR_RESET),
            // Selective erase → plain ED/EL at the cursor (no protection).
            StreamEvent::Ctrl(ScanEvent::SelectiveErase { line, ps }) => {
                let fin = if line { 'K' } else { 'J' };
                g.parser.advance(&mut g.term, format!("\x1b[{ps}{fin}").as_bytes());
            }
            // Record a modifiable mode's set/reset for DECRQM reporting.
            StreamEvent::Ctrl(ScanEvent::SetMode { dec, mode, set }) => {
                g.decrqm_shadow.insert((dec, mode), set);
            }
            // OSC 133 shell-integration marker. `B` (command-start) records the cursor as the
            // command's start; any other marker (prompt start / executed / finished) means
            // we're no longer editing a command, so clear it. The parser has already consumed
            // up to here, so the cursor is exactly at the command's first column.
            StreamEvent::Ctrl(ScanEvent::Osc133 { kind }) => {
                g.cmd_start = (kind == b'B').then(|| {
                    let p = g.term.renderable_content().cursor.point;
                    (p.line.0, p.column.0)
                });
            }
            // Kitty keyboard protocol: alacritty exposes the flags but never parses the `… u`
            // sequences, so we keep the mode stack here and answer the query from it.
            StreamEvent::Ctrl(ScanEvent::KittyKeyboard(op)) => {
                if let Some(reply) = apply_kitty_keyboard(&mut g.kitty_kbd_stack, op) {
                    replies.push(reply);
                }
            }
            // alacritty ignores XTWINOPS resize — resize the grid here, and remember to
            // resize the PTY once we release the lock. `None` dimensions keep the current
            // extent; values are clamped to a sane range (§13 OOM guard).
            StreamEvent::Ctrl(ScanEvent::Resize { rows, cols }) => {
                let (cur_cols, cur_rows) =
                    (g.term.grid().columns() as u16, g.term.grid().screen_lines() as u16);
                let cols = cols.unwrap_or(cur_cols).clamp(1, 1000);
                let rows = rows.unwrap_or(cur_rows).clamp(1, 1000);
                g.term.resize(TermSize::new(cols as usize, rows as usize));
                out.pty_resize = Some((cols, rows));
            }
            // Pixel resize → cells against the fixed cell metrics.
            StreamEvent::Ctrl(ScanEvent::ResizePixels { h, w }) => {
                let (cur_cols, cur_rows) =
                    (g.term.grid().columns() as u16, g.term.grid().screen_lines() as u16);
                let cols = w.map(|w| w / CELL_W_PX).unwrap_or(cur_cols).clamp(1, 1000);
                let rows = h.map(|h| h / CELL_H_PX).unwrap_or(cur_rows).clamp(1, 1000);
                g.term.resize(TermSize::new(cols as usize, rows as usize));
                out.pty_resize = Some((cols, rows));
            }
            // alacritty ignores ?1048 — apply the equivalent DECSC/DECRC.
            StreamEvent::Ctrl(ScanEvent::SaveRestoreCursor { save }) => {
                g.parser.advance(&mut g.term, if save { b"\x1b7" } else { b"\x1b8" });
            }
            // DECDSR device-status report — answered from fixed values, DECXCPR from the
            // live cursor; after earlier queued replies.
            StreamEvent::Ctrl(ScanEvent::Decdsr { ps, pid }) => {
                replies.extend(reply_rx.try_iter().map(|r| resolve_reply(r, &g.term)));
                let p = g.term.renderable_content().cursor.point;
                let (row, col) = ((p.line.0 + 1).max(1) as u16, (p.column.0 + 1) as u16);
                if let Some(reply) = decdsr_reply(ps, pid, row, col) {
                    replies.push(reply);
                }
            }
            // Size/state report — answered from the live grid + metrics, after any
            // DA/DSR/color replies queued earlier in the chunk.
            StreamEvent::Ctrl(ScanEvent::WinopReport(op)) => {
                replies.extend(reply_rx.try_iter().map(|r| resolve_reply(r, &g.term)));
                let (cols, rows) =
                    (g.term.grid().columns() as u16, g.term.grid().screen_lines() as u16);
                replies.push(winop_report(op, cols, rows));
            }
            // Inline image (iTerm2 OSC 1337): decode, anchor at the live cursor, and reserve
            // vertical space so following text flows below.
            StreamEvent::ItermImage(payload) => {
                if let Some(img) = parse_iterm_image(&payload) {
                    let cur = g.term.renderable_content().cursor.point;
                    let (anchor, col) = (cur.line.0, cur.column.0);
                    let base = g.term.grid().history_size();
                    let rows = ((img.height as f32 / LINE_HEIGHT).ceil() as usize).max(1);
                    g.parser.advance(&mut g.term, "\r\n".repeat(rows).as_bytes());
                    out.image_adds.push(PendingImage {
                        anchor,
                        base_history: base,
                        col,
                        kitty_id: None,
                        disp_cols: None,
                        disp_rows: None,
                        z: 0,
                        img,
                    });
                }
            }
            // Sixel graphics (DCS): rasterize + place like an inline image.
            StreamEvent::Sixel(payload) => {
                if let Some(img) = parse_sixel(&payload) {
                    let cur = g.term.renderable_content().cursor.point;
                    let (anchor, col) = (cur.line.0, cur.column.0);
                    let base = g.term.grid().history_size();
                    let rows = ((img.height as f32 / LINE_HEIGHT).ceil() as usize).max(1);
                    g.parser.advance(&mut g.term, "\r\n".repeat(rows).as_bytes());
                    out.image_adds.push(PendingImage {
                        anchor,
                        base_history: base,
                        col,
                        kitty_id: None,
                        disp_cols: None,
                        disp_rows: None,
                        z: 0,
                        img,
                    });
                }
            }
            // Kitty graphics (APC): decode chunked transmissions, place at the live cursor,
            // and ack.
            StreamEvent::Kitty(control, payload) => {
                kitty_acks.extend(kitty_response(&control));
                let kid = kitty_num(&control, "i");
                // `c=`/`r=` request a display size in cells (placement geometry);
                // `z=` is the stacking order (higher on top, negative under the text).
                let (dc, dr) = (kitty_num(&control, "c"), kitty_num(&control, "r"));
                let z = kitty_inum(&control, "z").unwrap_or(0);
                // Action selects behaviour (kitty default is transmit): `T` display,
                // `t` transmit-and-store, `p` place a stored image, `d` delete.
                match kitty_key(&control, "a").unwrap_or("t") {
                    action @ ("T" | "t") => {
                        if let Some(img) = decode_kitty_payload(&control, &payload) {
                            // Retain by id so a later `a=p` can place it again.
                            if let Some(id) = kid {
                                if g.kitty_images.len() >= MAX_KITTY_STORED
                                    && !g.kitty_images.contains_key(&id)
                                {
                                    if let Some(&k) = g.kitty_images.keys().next() {
                                        g.kitty_images.remove(&k);
                                    }
                                }
                                g.kitty_images.insert(id, img.clone());
                            }
                            if action == "T" {
                                place_kitty(
                                    g, &mut out.image_adds, store, &control, kid, dc, dr, z, img,
                                );
                            }
                        }
                    }
                    "p" => {
                        // Place a previously-transmitted image by id (with `c=`/`r=`).
                        if let Some(img) = kid.and_then(|id| g.kitty_images.get(&id).cloned()) {
                            place_kitty(
                                g, &mut out.image_adds, store, &control, kid, dc, dr, z, img,
                            );
                        }
                    }
                    // `a=d` delete request — applied to the shared store below.
                    "d" => out.kitty_deletes.push(control),
                    _ => {}
                }
            }
        }
    }
    g.parser.advance(&mut g.term, &bytes[cursor..]);
    replies.extend(reply_rx.try_iter().map(|r| resolve_reply(r, &g.term)));

    // DECRQSS status-string queries (unhandled by the engine). No cursor dependency, so
    // scanned over the whole chunk after parsing.
    for pt in g.dcs.feed(bytes) {
        replies.push(decrqss_reply(&pt, &g.term));
    }
    // Kitty acks last, in stream order (their timeline is position-sorted) — matching the
    // original ordering where the kitty loop ran after DECRQSS.
    replies.append(&mut kitty_acks);

    // Correct alacritty's DECRQM replies (§17): permanently-reset modes 0→4, and shadowed
    // modifiable modes to their tracked set/reset state. Done on the outgoing bytes, keyed
    // by the reply's own mode number.
    for r in replies.iter_mut() {
        if let Some(fixed) =
            decrqm_perm_reset(r).or_else(|| decrqm_modifiable(r, &g.decrqm_shadow))
        {
            *r = fixed;
        }
    }
    out
}

fn pump(
    rx: Receiver<PtyEvent>,
    state: Arc<Mutex<TermState>>,
    proxy: winit::event_loop::EventLoopProxy<UserEvent>,
    reply_rx: Receiver<Reply>,
    pty: Arc<Mutex<PtyHandle>>,
    image_store: Arc<Mutex<ImageStore>>,
    id: u64,
) {
    for ev in rx {
        match ev {
            PtyEvent::Output(bytes) => {
                // Collect every reply this chunk produces, in stream order, then write
                // them back to the PTY synchronously (a query must be answered before
                // the next output byte is processed — that's what apps block on).
                let ChunkOutput { replies, image_adds, kitty_deletes, pty_resize } =
                    if let Ok(mut g) = state.lock() {
                        process_chunk(&mut g, &bytes, &reply_rx, &image_store)
                    } else {
                        ChunkOutput::default()
                    };
                if !image_adds.is_empty() || !kitty_deletes.is_empty() {
                    if let Ok(mut store) = image_store.lock() {
                        for p in image_adds {
                            store.add(p);
                        }
                        for control in &kitty_deletes {
                            store.delete_kitty(control);
                        }
                    }
                }
                if let Some((cols, rows)) = pty_resize {
                    if let Ok(p) = pty.lock() {
                        let _ = p.resize(cols, rows, 0, 0);
                    }
                }
                if !replies.is_empty() {
                    if let Ok(mut p) = pty.lock() {
                        for r in &replies {
                            let _ = p.write(r);
                        }
                    }
                }
                let _ = proxy.send_event(UserEvent::Redraw);
            }
            PtyEvent::Exit(info) => {
                let _ = proxy.send_event(UserEvent::SessionExit { id, detail: info.detail });
                break;
            }
        }
    }
}

struct App {
    sessions: Vec<Session>,
    active: usize,
    // Split panes as a recursive tree; `focus` indexes its leaves in traversal order and
    // `layout.leaves()[focus] == active`. A lone `Leaf` is the classic single-pane view. Any tab
    // op resets it to `Leaf(active)`, so the session indices it stores stay valid.
    layout: Layout,
    focus: usize,
    // The divider currently being dragged, as an index into the per-frame divider list (stable
    // while the layout structure is unchanged; a drag only edits ratios).
    div_drag: Option<usize>,
    next_id: u64,
    proxy: winit::event_loop::EventLoopProxy<UserEvent>,
    // Active-session pointers (Arc-clones re-pointed on switch) so existing call sites
    // (`self.state` / `self.pty` / `self.images`) keep working.
    state: Arc<Mutex<TermState>>,
    pty: Arc<Mutex<PtyHandle>>,
    cols: u16,
    rows: u16,
    window: Option<Arc<Window>>,
    gfx: Option<Gfx>,
    /// AccessKit adapter (created with the window); drives the OS accessibility tree.
    a11y: Option<accesskit_winit::Adapter>,
    modifiers: ModifiersState,
    dumped: bool,
    // mouse / selection
    mouse_col: usize,
    mouse_row: usize,
    mouse_px: f64, // raw pixel X/Y, for tab-bar hit-testing
    mouse_py: f64,
    left_down: bool,
    tab_drag: Option<usize>, // grabbed tab's current index while dragging to reorder (None = not)
    last_click: Option<(std::time::Instant, usize, usize)>,
    click_count: u8,
    clipboard: Option<arboard::Clipboard>,
    osc52_policy: Osc52Policy,
    osc52_session_allow: bool,        // set when the user picks "allow for this session"
    osc52_prompt: Option<String>,     // a pending OSC-52 write awaiting consent (the payload)
    link_confirm: Option<String>,     // a hyperlink awaiting the open/cancel confirm modal
    paste_confirm: Option<String>,    // multi-line clipboard text awaiting the paste/cancel modal
    link_hover: bool,                 // cursor is over a link with Ctrl held (hand cursor shown)
    hovered_link: Option<(usize, usize, usize)>, // (row, start_col, end_col) to accent-underline
    title: String,
    /// WM_CLASS / app id (`--class`, default `sampa2`).
    class: String,
    /// `--hold`: keep the window open after the (last) session's process exits.
    hold: bool,
    /// Runtime flag set once a held session has exited — the next keypress closes.
    held: bool,
    images: Arc<Mutex<ImageStore>>,
    theme: Theme,
    font_size: f32,
    /// The configured font size, restored by zoom-reset (Ctrl+0).
    font_size_base: f32,
    font_family: String,
    cursor_style: CursorStyle,
    ligatures: bool,
    /// Background opacity (1.0 = opaque). Set at launch; a change needs a restart.
    opacity: f32,
    cursor_on: bool,
    blink: bool,
    /// Keyboard-shortcut help overlay (Ctrl+Shift+?).
    help_on: bool,
    /// Live keybindings (defaults + `[keybindings]` config overrides).
    keys: Keybindings,
    /// The in-progress IME composition (preedit) text, drawn at the cursor.
    preedit: String,
    /// The IME cursor byte range within `preedit` (winit's `Ime::Preedit` range).
    preedit_cursor: Option<(usize, usize)>,
    /// When set and still in the future, the visual bell border is flashing.
    bell_until: Option<std::time::Instant>,
    /// The live transient message in the bottom-right corner, if any (see [`Toast`]).
    toast: Option<Toast>,
    // search overlay
    search_on: bool,
    search_query: String,
    search_matches: Vec<Match>,
    search_idx: usize,
    // command palette
    palette_on: bool,
    palette_query: String,
    palette_all: Vec<String>,
    palette_filtered: Vec<PaletteMatch>,
    palette_idx: usize,
    palette_frecency: PaletteFrecency, // recency-weighted use counts for palette ordering
    // man panel
    man_on: bool,
    man_cmd: String,
    man_lines: Vec<String>,
    man_scroll: usize,
    man_loading: bool,
    man_query: String,     // in-panel search query (empty → no search); matches are highlighted
    man_searching: bool,   // true while typing the query (`/` mode); Enter confirms, Esc cancels
    // command preview (safe auto-run, gated by sampa-preview)
    preview_on: bool,
    preview_text: String,
    preview_ran: bool,
    preview_scroll: usize, // first visible output line (mouse-wheel scroll); reset on new output
    preview_line: String, // the command the current preview_text is for
    /// Debounce/supersede token: only the newest scheduled preview runs + is accepted.
    preview_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    // ps enhancement panel (spec-ps-native-1a.md) — decorate the last `ps aux` output.
    ps_on: bool,
    ps_view: Option<PsView>,
    ps_scroll: usize,
    ps_level: Level, // resolved level (1a quiet / 1b bars / 1c inspector)
    ps_sort: PsSort,
    // 1c inspector (spec §6) — active at the resolved Inspector level.
    ps_groups: Vec<GroupView>,
    ps_collapsed: Vec<bool>, // parallel to ps_groups
    /// Process name → one-line `whatis` description, looked up once per panel open
    /// (spec §5). Empty when man-db is absent, which renders a blank column.
    ps_desc: std::collections::HashMap<String, String>,
    ps_sel: usize,           // index into the current visual-line list
    ps_detail: Option<(u32, PsDetail)>, // enrich for the selected row's pid (cached)
    ps_filter: String,       // incremental filter on command/user (spec §6); empty = off
    ps_filter_editing: bool, // true while `/` is capturing keystrokes into ps_filter
    badges_on: bool,         // badge git/Claude folders in `ls` output (`folder_badges` key)
    badges: FolderBadges,
    ps_inplace: bool,        // in-place ps colouring of scrollback (spec §6 in-place render)
    // cd directory tree picker (spec-cd-tree-picker.md), overloaded on the ps chord.
    cd_on: bool,
    cd_root: String,       // the tree root (session cwd)
    cd_nodes: Vec<CdNode>, // flat visible list; collapsed subtrees are removed
    cd_sel: usize,
    // du disk-usage treemap (spec-du-treemap.md), also overloaded on the ps chord.
    du_on: bool,
    du_root: Option<DuNode>, // the parsed tree (None while scanning / on failure)
    du_zoom: Vec<usize>,     // child indices from the root to the current view node
    du_boxes: Vec<DuBox>,    // laid-out cells of the current view (for drawing + click hit-test)
    du_rings: bool,          // rings (sunburst) instead of the squarified treemap — `t` toggles
    du_arcs: Vec<DuArc>,     // laid-out sectors of the rings view (drawing + hit-test)
    du_hover: Option<usize>, // index into `du_arcs` under the pointer, for the readout strip
    du_focus: Option<usize>, // index into `du_arcs` moved by the arrow keys, same readout
    du_hub: Option<([f32; 2], f32)>, // rings centre + hub radius, for the centre label
    du_msg: Option<String>,  // status line: "scanning…", a timeout, or "empty"
    du_scanning: Option<usize>, // Some(dirs seen) while a scan is still running
    du_note: Option<String>,    // why the tree on screen is partial, if it is
    du_gen: std::sync::Arc<std::sync::atomic::AtomicU64>, // supersede token for the async scan
    // free memory gauge (spec-free-gauge.md), also overloaded on the ps chord.
    free_on: bool,
    free_info: Option<FreeInfo>,
    free_msg: Option<String>,
    df_on: bool,
    df_rows: Option<Vec<FsUsage>>, // parsed rows (None while running / on failure)
    df_msg: Option<String>,        // status line: "running df…", a timeout, or an error
    df_gen: std::sync::Arc<std::sync::atomic::AtomicU64>, // supersede token for the async run
    ping_on: bool,
    ping_report: Option<PingReport>, // parsed report (None while pinging / on failure)
    ping_msg: Option<String>,        // status line: "pinging host…", no-host, or an error
    ping_gen: std::sync::Arc<std::sync::atomic::AtomicU64>, // supersede token for the async run
    load_on: bool,
    load_info: Option<UptimeInfo>, // parsed loads (None on parse failure)
    load_cores: usize,             // CPU core count, to scale the load bars
    load_msg: Option<String>,      // status line when uptime is unavailable/unparseable
    net_on: bool,
    net_conns: Option<Vec<Conn>>, // parsed sockets (None on failure)
    net_msg: Option<String>,      // status line when ss is unavailable/unparseable
    git_on: bool,
    git_status: Option<GitStatus>, // parsed working-tree status (None on failure)
    git_msg: Option<String>,       // status line when git is unavailable/not a repo/unparseable
    // AI command suggester (opt-in; Sampa's only network surface — spec-ai-overlay.md)
    ai_on: bool,
    ai_query: String,
    ai_state: AiState,
    /// Supersede token: a reply whose gen ≠ this is stale and dropped.
    ai_gen: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Armed by `analyze_window_open`; the next `render_now` captures the frame to a PNG
    /// and hands it to the analyze thread (capture needs the GPU, which lives in render).
    pending_analyze: Option<PendingAnalyze>,
}

/// A screenshot-analysis request waiting for the next frame to be captured.
struct PendingAnalyze {
    gen: u64,
    params: sampa_ai::Params,
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        // The AccessKit adapter must be created before the window is first shown, so
        // start hidden, attach the adapter, then reveal.
        let attrs = with_app_id(
            Window::default_attributes()
                .with_title(&self.title)
                .with_transparent(self.opacity < 1.0)
                .with_visible(false),
            &self.class,
        );
        let window = Arc::new(event_loop.create_window(attrs).expect("create window"));
        let a11y = accesskit_winit::Adapter::with_event_loop_proxy(&window, self.proxy.clone());
        window.set_ime_allowed(true); // enable IME (compose / CJK input)
        window.set_visible(true);
        let gfx = pollster::block_on(Gfx::new(
            Arc::clone(&window),
            Arc::clone(&self.images),
            self.theme,
            self.font_size,
            self.font_family.clone(),
            self.cursor_style,
            self.ligatures,
            self.opacity,
        ));
        self.window = Some(window);
        self.gfx = Some(gfx);
        self.a11y = Some(a11y);
        if let Ok(cmd) = std::env::var("SAMPA_AUTORUN") {
            self.pty_write(format!("{cmd}\r").as_bytes());
        }
        self.request_redraw();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            // Coalesce output bursts: mark the window dirty and let winit deliver a
            // single RedrawRequested per frame (DESIGN §4.3 — one draw per vsync,
            // drop intermediate frames, never intermediate state).
            UserEvent::Redraw => {
                self.drain_app_events();
                self.request_redraw();
            }
            UserEvent::SessionExit { id, detail } => {
                let _ = detail;
                if let Some(idx) = self.sessions.iter().position(|s| s.id == id) {
                    if self.hold && self.sessions.len() == 1 {
                        // --hold: freeze the final output on screen; a keypress closes.
                        self.held = true;
                        self.request_redraw();
                    } else if self.close_session(idx) {
                        event_loop.exit(); // last tab closed
                    }
                }
            }
            UserEvent::ConfigReload => self.reload_config(),
            UserEvent::ManReady { cmd, lines } => self.man_ready(cmd, lines),
            UserEvent::PreviewReady { gen, line, ran, text } => self.preview_ready(gen, line, ran, text),
            UserEvent::AiReady { gen, result } => self.ai_ready(gen, result),
            UserEvent::AiExplainReady { gen, command, result } => {
                self.ai_explain_ready(gen, command, result)
            }
            UserEvent::UrlPreviewReady { gen, result } => self.url_preview_ready(gen, result),
            UserEvent::AiAnalyzeReady { gen, result } => self.ai_analyze_ready(gen, result),
            UserEvent::DuReady { gen, result } => self.du_ready(gen, result),
            UserEvent::DuProgress { gen, tree, dirs } => self.du_progress(gen, tree, dirs, None),
            UserEvent::DuTruncated { gen, tree, dirs, note } => {
                self.du_progress(gen, tree, dirs, Some(note))
            }
            UserEvent::DfReady { gen, result } => self.df_ready(gen, result),
            UserEvent::PingReady { gen, result } => self.ping_ready(gen, result),
            UserEvent::AccessKit(e) => {
                // A screen reader attached / requested the tree — push the current one.
                if matches!(e.window_event, accesskit_winit::WindowEvent::InitialTreeRequested) {
                    self.update_a11y();
                }
            }
            UserEvent::CursorBlink => {
                if self.blink {
                    self.cursor_on = !self.cursor_on;
                    self.request_redraw();
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        // Let the AccessKit adapter observe every window event (focus, geometry, …).
        if let (Some(a), Some(w)) = (self.a11y.as_mut(), self.window.as_ref()) {
            a.process_event(w, &event);
        }
        match event {
            WindowEvent::CloseRequested => {
                for s in &self.sessions {
                    if let Ok(mut p) = s.pty.lock() {
                        let _ = p.kill();
                    }
                }
                event_loop.exit();
            }
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m.state();
                // Ctrl press/release toggles the link hover affordance without a mouse move.
                self.update_link_hover();
            }
            WindowEvent::Resized(size) => {
                self.resize(size.width.max(1), size.height.max(1));
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => self.render_now(),
            WindowEvent::Ime(ime) => match ime {
                // The composed result: send it to the shell like typed input.
                Ime::Commit(text) => {
                    self.preedit.clear();
                    self.preedit_cursor = None;
                    if !text.is_empty() {
                        self.pty_write(text.as_bytes());
                        self.schedule_preview();
                        self.scroll(Scroll::Bottom);
                        self.cursor_on = true;
                    }
                    self.request_redraw();
                }
                // Composition in progress: show it underlined at the cursor, with the
                // IME caret marked at the reported byte range.
                Ime::Preedit(text, range) => {
                    self.preedit = text;
                    self.preedit_cursor = range;
                    self.request_redraw();
                }
                Ime::Enabled | Ime::Disabled => {
                    self.preedit.clear();
                    self.preedit_cursor = None;
                    self.request_redraw();
                }
            },
            // Key releases are dropped unless the app enabled the kitty "report event types"
            // level (`CSI > 3 u`) — then each release is reported as an escape (`…:3 u`).
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Released => {
                let (app_cursor, app_keypad, event_types) = self
                    .state
                    .lock()
                    .map(|g| {
                        let mode = g.term.mode();
                        let et = g.kitty_kbd_stack.last().copied().unwrap_or(0) & 0b10 != 0;
                        (mode.contains(TermMode::APP_CURSOR), mode.contains(TermMode::APP_KEYPAD), et)
                    })
                    .unwrap_or((false, false, false));
                if event_types {
                    let m = self.modifiers;
                    let numpad = event.location == KeyLocation::Numpad;
                    let bytes = encode_key_kitty(
                        &event.logical_key,
                        event.text.as_deref(),
                        m.shift_key(),
                        m.alt_key(),
                        m.control_key(),
                        m.super_key(),
                        app_cursor,
                        app_keypad,
                        numpad,
                        3,     // release
                        false, // report-all is moot: a release is always an escape
                        false, // no associated text on a release
                    );
                    if !bytes.is_empty() {
                        self.pty_write(&bytes);
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                // --hold: the process has exited and the window is frozen; any key closes.
                if self.held {
                    event_loop.exit();
                    return;
                }
                let m = self.modifiers;
                let action = self.keys.action_for(&event.logical_key, m);
                let is_esc = matches!(&event.logical_key, Key::Named(NamedKey::Escape));
                // Modal overlays capture keys while open, closing on their bound toggle
                // action (so a rebind still closes them) or Esc — scoped so Esc is never
                // swallowed for anyone else. Only one of these can be open at a time.
                // The OSC-52 consent modal takes precedence over every other overlay: it
                // gates a clipboard write the user must explicitly allow or deny.
                if self.osc52_prompt.is_some() {
                    self.osc52_key(&event.logical_key);
                    return;
                }
                // The link-open confirm modal likewise gates opening a URL in the browser.
                if self.link_confirm.is_some() {
                    self.link_confirm_key(&event.logical_key);
                    return;
                }
                // The multi-line paste confirm modal gates running pasted commands.
                if self.paste_confirm.is_some() {
                    self.paste_confirm_key(&event.logical_key);
                    return;
                }
                if self.help_on {
                    if action == Some(Action::Help) || is_esc {
                        self.help_on = false;
                        self.request_redraw();
                    }
                    return;
                }
                if self.man_on {
                    if action == Some(Action::ToggleMan) {
                        self.man_close();
                    } else {
                        self.man_key(&event.logical_key, event.text.as_deref());
                    }
                    return;
                }
                if self.ps_on {
                    if action == Some(Action::EnhancePs) {
                        self.ps_close();
                    } else {
                        self.ps_key(&event.logical_key);
                    }
                    return;
                }
                if self.cd_on {
                    if action == Some(Action::EnhancePs) {
                        self.cd_close();
                    } else {
                        self.cd_key(&event.logical_key);
                    }
                    return;
                }
                if self.du_on {
                    if action == Some(Action::EnhancePs) {
                        self.du_close();
                    } else {
                        self.du_key(&event.logical_key);
                    }
                    return;
                }
                if self.free_on {
                    self.free_key(&event.logical_key);
                    return;
                }
                if self.df_on {
                    self.df_key(&event.logical_key);
                    return;
                }
                if self.ping_on {
                    self.ping_key(&event.logical_key);
                    return;
                }
                if self.load_on {
                    self.load_key(&event.logical_key);
                    return;
                }
                if self.net_on {
                    self.net_key(&event.logical_key);
                    return;
                }
                if self.git_on {
                    self.git_key(&event.logical_key);
                    return;
                }
                if self.palette_on {
                    if action == Some(Action::Palette) {
                        self.palette_close();
                    } else {
                        self.palette_key(&event.logical_key, event.text.as_deref(), self.modifiers.shift_key());
                    }
                    return;
                }
                if self.ai_on {
                    if action == Some(Action::Ai) {
                        self.ai_close();
                    } else {
                        self.ai_key(&event.logical_key, event.text.as_deref());
                    }
                    return;
                }
                if self.search_on {
                    if action == Some(Action::Search) {
                        self.search_close();
                    } else {
                        self.search_key(&event.logical_key, event.text.as_deref(), m.shift_key());
                    }
                    return;
                }
                // Shift+PageUp/PageDown scroll scrollback locally (never reach the PTY).
                if m.shift_key() {
                    match &event.logical_key {
                        Key::Named(NamedKey::PageUp) => {
                            self.scroll(Scroll::PageUp);
                            return;
                        }
                        Key::Named(NamedKey::PageDown) => {
                            self.scroll(Scroll::PageDown);
                            return;
                        }
                        _ => {}
                    }
                }
                // Dispatch a bound app action (never reaches the PTY).
                if let Some(a) = action {
                    self.dispatch(a, event_loop);
                    return;
                }
                let (app_cursor, app_keypad, kitty_kbd, report_all, assoc_text, event_types) = self
                    .state
                    .lock()
                    .map(|g| {
                        let mode = g.term.mode();
                        // Kitty keyboard is tracked in our shadow stack (the VT engine doesn't
                        // parse it): the disambiguate bit turns it on, the report-all bit makes
                        // even plain presses escapes, the associated-text bit attaches the typed
                        // text to those escapes, and the event-types bit distinguishes a key
                        // repeat from a first press.
                        let flags = g.kitty_kbd_stack.last().copied().unwrap_or(0);
                        (mode.contains(TermMode::APP_CURSOR), mode.contains(TermMode::APP_KEYPAD), flags & 0b1 != 0, flags & 0b1000 != 0, flags & 0b10000 != 0, flags & 0b10 != 0)
                    })
                    .unwrap_or((false, false, false, false, false, false));
                let numpad = event.location == KeyLocation::Numpad;
                // An auto-repeat is event type 2 — but only when the app enabled event types;
                // otherwise a repeat is indistinguishable from a fresh press (event type 1).
                let kitty_event = if event_types && event.repeat { 2 } else { 1 };
                // When the app negotiated the kitty keyboard protocol, encode key presses in its
                // unambiguous form; otherwise the legacy encoding (unchanged for every app that
                // hasn't opted in).
                let bytes = if kitty_kbd {
                    encode_key_kitty(
                        &event.logical_key,
                        event.text.as_deref(),
                        m.shift_key(),
                        m.alt_key(),
                        m.control_key(),
                        m.super_key(),
                        app_cursor,
                        app_keypad,
                        numpad,
                        kitty_event, // 1 press, 2 repeat
                        report_all,
                        assoc_text,
                    )
                } else {
                    encode_key(
                        &event.logical_key,
                        event.text.as_deref(),
                        m.shift_key(),
                        m.alt_key(),
                        m.control_key(),
                        app_cursor,
                        app_keypad,
                        numpad,
                        1, // press (legacy path: unchanged)
                    )
                };
                if !bytes.is_empty() {
                    self.schedule_preview(); // debounced safe auto-run (no-op if off)
                    self.pty_write(&bytes);
                    self.scroll(Scroll::Bottom); // typing snaps to the live prompt
                    self.cursor_on = true; // show the cursor on activity
                }
            }
            WindowEvent::CursorMoved { position, .. } => self.on_cursor_moved(position.x, position.y),
            WindowEvent::MouseInput { state, button, .. } => {
                self.on_mouse_button(button, state == ElementState::Pressed)
            }
            WindowEvent::MouseWheel { delta, .. } => self.on_mouse_wheel(delta),
            WindowEvent::Focused(focused) => self.on_focus(focused),
            _ => {}
        }
    }
}

/// Which tab becomes active after removing tab `closed` (with `remaining` ≥ 1 left):
/// shift down if the closed tab was before it, else clamp to the new last.
fn active_after_close(active: usize, closed: usize, remaining: usize) -> usize {
    if closed < active {
        active - 1
    } else {
        active.min(remaining - 1)
    }
}

/// Top of the terminal grid in pixels: below the tab bar when it's visible
/// (more than one tab), otherwise the normal top padding.
fn top_offset(ntabs: usize) -> f32 {
    if ntabs > 1 {
        TAB_BAR_H
    } else {
        PAD
    }
}

/// Tab index under a tab-bar click at pixel `px` (tab-strip width `w`, `ntabs` ≥ 1),
/// with tabs laid out as equal-width segments across that width.
fn tab_at_px(px: f64, w: f32, ntabs: usize) -> usize {
    let tabw = (w / ntabs as f32).max(1.0) as f64;
    ((px / tabw).floor() as usize).min(ntabs - 1)
}

/// Width the tab segments occupy — the rest of the bar (`NEW_TAB_W` on the right) is the
/// "+" new-tab button. Every tab-strip layout (hit-test, quads, labels) uses this.
fn tabs_area_w(w: f32) -> f32 {
    (w - NEW_TAB_W).max(1.0)
}

/// What a tab-bar click at `px` hits (window width `w`): `Some(i)` a tab segment, or `None`
/// the "+" new-tab button on the right.
fn tab_bar_hit(px: f64, w: f32, ntabs: usize) -> Option<usize> {
    if px >= tabs_area_w(w) as f64 {
        None // the "+" button
    } else {
        Some(tab_at_px(px, tabs_area_w(w), ntabs))
    }
}

/// Where the index `idx` lands after moving the element at `from` to `to` in a Vec (the
/// remap tab-drag reordering applies to `active`/`panes`). Pure, so it's unit-tested.
fn move_index(idx: usize, from: usize, to: usize) -> usize {
    if idx == from {
        to
    } else if from < to && idx > from && idx <= to {
        idx - 1 // elements between shift left toward the vacated slot
    } else if from > to && idx >= to && idx < from {
        idx + 1 // elements between shift right
    } else {
        idx
    }
}

/// Linear blend of two sRGB byte colors, `t` in [0,1] toward `b`.
fn blend(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    let f = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (x as f32 * (1.0 - f) + y as f32 * f).round() as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2])]
}

/// All matches of `query` across the whole buffer (scrollback included), left-to-right
/// top-to-bottom, capped at `max`. Empty on an invalid regex or empty query.
fn find_matches<L: EventListener>(term: &Term<L>, query: &str, max: usize) -> Vec<Match> {
    if query.is_empty() {
        return Vec::new();
    }
    let Ok(mut re) = RegexSearch::new(query) else {
        return Vec::new();
    };
    let start = Point::new(term.topmost_line(), Column(0));
    let end = Point::new(term.bottommost_line(), term.last_column());
    RegexIter::new(start, end, Direction::Right, term, &mut re)
        .take(max)
        .collect()
}

/// A ranked palette result: the command name and the char indices to emphasize
/// (`docs/spec-command-palette-search.md` §6).
#[derive(Clone, Debug, PartialEq)]
struct PaletteMatch {
    name: String,
    hits: Vec<usize>,
}

/// Word-boundary characters (spec §4): a token starting right after one of these scores
/// as a boundary hit (so `grep` ranks well in `git-grep`, `ast-grep`).
fn is_word_boundary(c: char) -> bool {
    matches!(c, '-' | '_' | '.' | '/' | '@' | '+')
}

/// First index at which `needle` occurs contiguously in `hay`.
fn find_subslice(hay: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()] == *needle)
}

/// Score one whitespace-free token (already ASCII-lowercased) against a command's
/// lowercased chars (spec §4): first matching tier wins — exact > substring >
/// subsequence — so any substring match always beats any subsequence-only match.
/// Returns `(score, hit_indices)` or `None` if the token doesn't match at all.
fn score_token(cmd: &[char], t: &[char]) -> Option<(i32, Vec<usize>)> {
    if t.is_empty() {
        return Some((0, Vec::new()));
    }
    // Tier 1: exact.
    if cmd == t {
        return Some((1000, (0..t.len()).collect()));
    }
    // Tier 2: substring at first index `s`.
    if let Some(s) = find_subslice(cmd, t) {
        let mut score = 200 - (s.min(100) as i32);
        if s == 0 {
            score += 100; // prefix
        } else if is_word_boundary(cmd[s - 1]) {
            score += 60; // word boundary
        }
        return Some((score, (s..s + t.len()).collect()));
    }
    // Tier 3: subsequence (greedy, first-fit) with gap penalty + contiguity/prefix bonus.
    let mut score = 0i32;
    let mut hits = Vec::with_capacity(t.len());
    let mut cursor = 0usize;
    let mut prev: Option<usize> = None;
    for &tc in t {
        let idx = (cursor..cmd.len()).find(|&j| cmd[j] == tc)?;
        score -= (idx - cursor) as i32; // chars skipped
        if prev == Some(idx.wrapping_sub(1)) {
            score += 5; // adjacent to previous match
        }
        if idx == 0 {
            score += 10; // prefix
        }
        prev = Some(idx);
        cursor = idx + 1;
        hits.push(idx);
    }
    Some((score, hits))
}

/// Score a command against all query tokens (spec §3/§5): every token must match
/// (logical AND); the score is the sum of token scores minus a mild length penalty,
/// and the hit set is the union of per-token hits. `None` if any token fails.
fn score_command(cmd: &str, tokens: &[Vec<char>]) -> Option<(f64, Vec<usize>)> {
    let lower: Vec<char> = cmd.chars().map(|c| c.to_ascii_lowercase()).collect();
    let mut total = 0i32;
    let mut hits: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    for t in tokens {
        let (s, idxs) = score_token(&lower, t)?;
        total += s;
        hits.extend(idxs);
    }
    Some((total as f64 - lower.len() as f64 * 0.1, hits.into_iter().collect()))
}

/// Rank `all` against `query` per the palette-search spec: whitespace-split into tokens
/// (AND), tiered scoring, best-first (stable so ties keep input order), capped at `max`.
/// An empty query returns the head of the list with no hits (the full command list).
/// Recency-weighted use count for palette **frecency** ordering: a command's raw `count`
/// scaled by how recently it was last picked, so a command used a lot long ago still yields
/// to one used a little just now. Buckets (like Firefox's frecency): <1h ×4, <1d ×2, <1wk ×1,
/// older ×0.3. Pure, so the ranking is unit-tested. A `last` in the future clamps to "just now".
fn frecency_score(count: u32, last_unix: u64, now_unix: u64) -> f64 {
    if count == 0 {
        return 0.0;
    }
    let age = now_unix.saturating_sub(last_unix);
    let recency = if age < 3_600 {
        4.0
    } else if age < 86_400 {
        2.0
    } else if age < 604_800 {
        1.0
    } else {
        0.3
    };
    count as f64 * recency
}

/// Persistent palette usage for frecency ordering: command name → (pick count, last-used unix).
/// Stored as one `name\tcount\tlast` TSV row per command under `$XDG_STATE_HOME/sampa2/`.
#[derive(Default)]
struct PaletteFrecency {
    uses: std::collections::HashMap<String, (u32, u64)>,
}

impl PaletteFrecency {
    /// Frecency file path: `$XDG_STATE_HOME/sampa2/palette-frecency.tsv`, falling back to
    /// `$HOME/.local/state/sampa2/…` (XDG state dir — usage data, not config or cache).
    fn path() -> Option<std::path::PathBuf> {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/state")))?;
        Some(base.join("sampa2").join("palette-frecency.tsv"))
    }

    /// Load from the given TSV path; fails safe to empty (missing file, unreadable, bad rows).
    fn load(path: &std::path::Path) -> Self {
        let mut uses = std::collections::HashMap::new();
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines() {
                let mut f = line.split('\t');
                if let (Some(name), Some(c), Some(l)) = (f.next(), f.next(), f.next()) {
                    if let (Ok(count), Ok(last)) = (c.parse::<u32>(), l.parse::<u64>()) {
                        if !name.is_empty() {
                            uses.insert(name.to_string(), (count, last));
                        }
                    }
                }
            }
        }
        PaletteFrecency { uses }
    }

    /// Record one pick of `name` at `now` (increment count, refresh the timestamp).
    fn bump(&mut self, name: &str, now: u64) {
        let e = self.uses.entry(name.to_string()).or_insert((0, now));
        e.0 = e.0.saturating_add(1);
        e.1 = now;
    }

    /// Frecency of `name` at `now` (0 if never picked).
    fn score(&self, name: &str, now: u64) -> f64 {
        self.uses.get(name).map_or(0.0, |&(c, l)| frecency_score(c, l, now))
    }

    /// Write the TSV back (creating the parent dir). Best-effort; a write failure is ignored so
    /// the palette never breaks on a read-only state dir.
    fn save(&self, path: &std::path::Path) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut out = String::new();
        for (name, (c, l)) in &self.uses {
            out.push_str(&format!("{name}\t{c}\t{l}\n"));
        }
        let _ = std::fs::write(path, out);
    }
}

/// Current unix time in seconds (0 if the clock is before the epoch — only affects ordering).
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Filter + rank commands for the palette. `frec` gives each command's frecency (recency-
/// weighted use count). With no query, the list is ordered by frecency (used commands first,
/// the rest in input order). With a query, fuzzy relevance is primary and frecency only breaks
/// ties — a used command outranks an equally-good unused one, but never a better match.
fn filter_commands(all: &[String], query: &str, max: usize, frec: impl Fn(&str) -> f64) -> Vec<PaletteMatch> {
    let tokens: Vec<Vec<char>> = query
        .split_whitespace()
        .map(|t| t.chars().map(|c| c.to_ascii_lowercase()).collect())
        .collect();
    if tokens.is_empty() {
        // Stable sort by frecency desc; unused commands (score 0) keep input (alphabetical) order.
        let mut ranked: Vec<&String> = all.iter().collect();
        ranked.sort_by(|a, b| {
            frec(b).partial_cmp(&frec(a)).unwrap_or(std::cmp::Ordering::Equal)
        });
        return ranked
            .into_iter()
            .take(max)
            .map(|c| PaletteMatch { name: c.clone(), hits: Vec::new() })
            .collect();
    }
    let mut scored: Vec<(f64, f64, &String, Vec<usize>)> = all
        .iter()
        .filter_map(|c| score_command(c, &tokens).map(|(s, h)| (s, frec(c), c, h)))
        .collect();
    // Fuzzy score primary (desc), frecency secondary (desc), then input order (spec §5.2).
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    scored
        .into_iter()
        .take(max)
        .map(|(_, _, c, h)| PaletteMatch { name: c.clone(), hits: h })
        .collect()
}

/// Prettify a chord for display (spec §4): map only the *final* key token to a symbol,
/// leaving modifiers and letter/digit tokens as-is. Unknown tokens display verbatim.
fn prettify_chord(chord: &str) -> String {
    let mut tokens: Vec<String> = chord.split('+').map(str::to_string).collect();
    if let Some(last) = tokens.last_mut() {
        let sym = match last.as_str() {
            "Slash" => "?",
            "Equal" => "=",
            "Plus" => "+",
            "Minus" => "−",
            "Right" => "→",
            "Left" => "←",
            "Up" => "↑",
            "Down" => "↓",
            other => other,
        };
        *last = sym.to_string();
    }
    tokens.join("+")
}

/// A parsed key chord: required modifiers + a normalized key token (spec §4 form, e.g.
/// `T`, `Tab`, `Slash`, `Equal`). Events normalize to the same space for matching.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
struct Chord {
    ctrl: bool,
    shift: bool,
    alt: bool,
    key: String,
}

/// Parse a `Ctrl+Shift+T`-style chord string. `None` if empty or malformed (a missing
/// binding then simply never matches — spec §5).
fn parse_chord(s: &str) -> Option<Chord> {
    let mut c = Chord::default();
    for tok in s.split('+') {
        match tok {
            "Ctrl" | "Control" => c.ctrl = true,
            "Shift" => c.shift = true,
            "Alt" | "Meta" => c.alt = true,
            "" => return None,
            k if c.key.is_empty() => c.key = k.to_string(),
            _ => return None, // two keys → malformed
        }
    }
    (!c.key.is_empty()).then_some(c)
}

/// Normalize a winit logical key to a chord token so a live event compares equal to a
/// parsed chord. Letters uppercase; shifted symbols fold to their base name so the
/// Shift bit is the only signal (`/`+`?`→`Slash`, `=`+`+`→`Equal`, `-`+`_`→`Minus`).
fn normalize_key(key: &Key) -> Option<String> {
    match key {
        Key::Named(NamedKey::Tab) => Some("Tab".into()),
        Key::Named(NamedKey::Enter) => Some("Enter".into()),
        Key::Named(NamedKey::Space) => Some("Space".into()),
        Key::Character(s) => match s.as_str() {
            "/" | "?" => Some("Slash".into()),
            "=" | "+" => Some("Equal".into()),
            "-" | "_" => Some("Minus".into()),
            c if c.chars().count() == 1 => Some(c.to_uppercase()),
            _ => None,
        },
        _ => None,
    }
}

/// The live keybinding table: each action's chord string (for display) + its parsed
/// Diagnostics for `[keybindings]` config overrides: an entry naming an **unknown action**
/// (silently ignored otherwise), or a **chord that doesn't parse** (which would leave the
/// action unbound). Returns one human-readable line per problem, action-key-sorted for a
/// stable order; empty when the config is clean. Pure over its input, so it's unit-tested.
fn keybinding_diagnostics(overrides: &std::collections::HashMap<String, String>) -> Vec<String> {
    let known: std::collections::HashSet<&str> = ACTIONS.iter().map(|(_, key, _, _)| *key).collect();
    let mut keys: Vec<&String> = overrides.keys().collect();
    keys.sort();
    keys.into_iter()
        .filter_map(|key| {
            let val = &overrides[key];
            if !known.contains(key.as_str()) {
                Some(format!("[keybindings] unknown action '{key}' (ignored)"))
            } else if parse_chord(val).is_none() {
                Some(format!("[keybindings] {key}: invalid chord '{val}' (left unbound)"))
            } else {
                None
            }
        })
        .collect()
}

/// form (for matching). Built from [`ACTIONS`] defaults with `[keybindings]` overrides.
struct Keybindings {
    map: Vec<(Action, String, Option<Chord>)>,
}

impl Keybindings {
    /// Build the binding map from a given override set (defaults for anything not overridden).
    fn from_overrides(overrides: &std::collections::HashMap<String, String>) -> Self {
        let map = ACTIONS
            .iter()
            .map(|(a, key, _label, def)| {
                let s = overrides.get(*key).cloned().unwrap_or_else(|| def.to_string());
                let parsed = parse_chord(&s);
                (*a, s, parsed)
            })
            .collect();
        Self { map }
    }

    /// Load defaults + `[keybindings]` overrides from the config file (no diagnostics — used
    /// for throwaway rebuilds like the help overlay).
    fn load() -> Self {
        Self::from_overrides(&read_keybinding_overrides())
    }

    /// Like [`load`], but first prints a diagnostic for each bad `[keybindings]` entry (an
    /// unknown action or an unparseable chord) to stderr — used at startup and on live reload
    /// so a config typo isn't silently ignored.
    fn load_and_report() -> Self {
        let overrides = read_keybinding_overrides();
        for d in keybinding_diagnostics(&overrides) {
            eprintln!("sampa2: {d}");
        }
        Self::from_overrides(&overrides)
    }

    /// The action bound to a live key event, if any.
    fn action_for(&self, key: &Key, m: ModifiersState) -> Option<Action> {
        let ekey = normalize_key(key)?;
        let e = Chord { ctrl: m.control_key(), shift: m.shift_key(), alt: m.alt_key(), key: ekey };
        self.map.iter().find(|(_, _, ch)| ch.as_ref() == Some(&e)).map(|(a, _, _)| *a)
    }

    /// The (unprettified) chord string bound to `action`.
    fn chord_str(&self, action: Action) -> &str {
        self.map.iter().find(|(a, _, _)| *a == action).map(|(_, s, _)| s.as_str()).unwrap_or("")
    }

    /// The help overlay's rows — `(prettified chord, label)` — rebuilt each open (§5) so
    /// a rebind shows immediately: the §3a actions in order, then the §3b fixed rows
    /// (Paste from its live binding; scroll/Esc are literals). Empty chords are skipped.
    fn help_rows(&self) -> Vec<(String, String)> {
        self.shortcut_rows("This help", "Close this help, an overlay, or a panel")
    }

    /// The shortcut rows shared by the overlay and `sampa2 help`, which differ only in how
    /// they name the `help` action and the Esc row (the overlay *is* "this help"; the
    /// printed guide isn't).
    fn shortcut_rows(&self, help_label: &str, esc_label: &str) -> Vec<(String, String)> {
        let mut rows: Vec<(String, String)> = ACTIONS
            .iter()
            .filter(|(a, _, _, _)| *a != Action::Paste)
            .filter_map(|(a, _, label, _)| {
                let c = self.chord_str(*a);
                let label = if *a == Action::Help { help_label } else { label };
                (!c.is_empty()).then(|| (prettify_chord(c), label.to_string()))
            })
            .collect();
        let paste = self.chord_str(Action::Paste);
        if !paste.is_empty() {
            rows.push((prettify_chord(paste), "Paste".to_string()));
        }
        rows.push(("Shift+PageUp".to_string(), "Scroll history up".to_string()));
        rows.push(("Shift+PageDown".to_string(), "Scroll history down".to_string()));
        rows.push(("Esc".to_string(), esc_label.to_string()));
        rows
    }
}

/// The commands `Action::EnhancePs` routes to a dedicated view (everything else gets the ps
/// decorator), in the order the guide lists them. Kept beside [`enhance_view_for`] by a test.
const ENHANCE_COMMANDS: &[&str] = &["cd", "du", "free", "df", "ping", "uptime", "netstat", "ss", "git"];

/// `sampa2 help` — a plain-text guide to using the terminal, printed to stdout. Like the
/// overlay, every shortcut it names comes from the live keybindings (defaults + config), so a
/// rebind shows up here too. `config` is the config file's path and whether it exists yet;
/// `bold` styles the section headings (only when writing to a terminal).
fn usage_guide(keys: &Keybindings, config: Option<(&std::path::Path, bool)>, bold: bool) -> String {
    use std::fmt::Write as _;
    let chord = |a: Action| match keys.chord_str(a) {
        "" => "(unbound)".to_string(),
        c => prettify_chord(c),
    };
    let head = |s: &str| if bold { format!("\x1b[1m{s}\x1b[0m") } else { s.to_string() };
    let table = |out: &mut String, rows: &[(String, String)]| {
        let w = rows.iter().map(|(k, _)| k.chars().count()).max().unwrap_or(0);
        for (k, v) in rows {
            let pad = w - k.chars().count();
            let _ = writeln!(out, "  {k}{}  {v}", " ".repeat(pad));
        }
    };
    let mut out = String::new();

    let _ = writeln!(out, "{}", head(&format!("Sampa terminal {} — how to use it", env!("CARGO_PKG_VERSION"))));
    out.push('\n');
    out.push_str(
        "  Sampa is a regular terminal running your shell, plus keyboard-driven\n  \
         helpers. Most helpers act on the command you have typed at the prompt:\n  \
         type it (don't press Enter), then press the helper's shortcut. Helpers\n  \
         are read-only — anything that builds a command types it at your prompt\n  \
         for you to run; nothing runs on its own.\n\n",
    );

    let _ = writeln!(out, "{}", head("KEYBOARD SHORTCUTS"));
    table(&mut out, &keys.shortcut_rows("Show the shortcut overlay", "Close an overlay or panel"));
    out.push('\n');

    let _ = writeln!(out, "{}", head(&format!("ENHANCE VIEWS — {} on the typed command", chord(Action::EnhancePs))));
    let mut views: Vec<(String, String)> = ENHANCE_COMMANDS
        .iter()
        .filter_map(|c| enhance_view_for(c).map(|v| (c.to_string(), v.to_string())))
        .collect();
    views.push(("anything else".into(), "ps decorator (sorting, bars, inspector)".into()));
    table(&mut out, &views);
    let _ = writeln!(
        out,
        "  In the du view, t toggles treemap/rings.\n  {} colours ps output in place.\n",
        chord(Action::EnhancePsInplace)
    );

    let _ = writeln!(out, "{}", head(&format!("MAN PANEL — {}", chord(Action::ToggleMan))));
    out.push_str(
        "  Shows the man page of the typed command. For gh, cargo, npm, docker, kubectl,\n  \
         helm and aws it shows a cheat-sheet of subcommands instead; type a subcommand\n  \
         (e.g. \"gh repo\") to drill in.\n\n",
    );

    let _ = writeln!(out, "{}", head("MOUSE"));
    table(
        &mut out,
        &[
            ("Drag".into(), "Select text (double-click: word, triple-click: line, Alt: block)".into()),
            ("Middle-click".into(), "Paste the last selection".into()),
            ("Ctrl+click".into(), "Open a link (asks first)".into()),
            ("Wheel".into(), "Scroll history (Shift+wheel when an app captures the mouse)".into()),
            ("Tab bar".into(), "Click to switch, drag to reorder, + for a new tab".into()),
            ("Pane divider".into(), "Drag to resize split panes".into()),
        ],
    );
    out.push('\n');

    let _ = writeln!(out, "{}", head("OPT-IN FEATURES (off by default, they use the network)"));
    let _ = writeln!(
        out,
        "  AI ({}, {}, {}): set [ai] enabled = true in the\n  \
         config and export ANTHROPIC_API_KEY in your shell, then relaunch Sampa.",
        chord(Action::Ai),
        chord(Action::Explain),
        chord(Action::AnalyzeWindow)
    );
    let _ = writeln!(
        out,
        "  URL preview ({}): set [url_preview] enabled = true in the config.\n",
        chord(Action::PreviewUrl)
    );

    let _ = writeln!(out, "{}", head("SHELL INTEGRATION (recommended)"));
    out.push_str(
        "  Add one line to your shell rc so the helpers see exactly what you typed:\n    \
         eval \"$(sampa2 --shell-integration zsh)\"    # ~/.zshrc\n    \
         eval \"$(sampa2 --shell-integration bash)\"   # ~/.bashrc\n  \
         It also defines `help` in the shell to print this guide (in bash,\n  \
         `help <builtin>` still shows bash's own help).\n\n",
    );

    let _ = writeln!(out, "{}", head("FOLDER BADGES (with the shell integration)"));
    out.push_str(
        "  ls marks project folders with a dot after the name: small and dim for git,\n  \
         large and coloured for git + Claude Code, a ring for Claude Code alone.\n  \
         Turn it off with folder_badges = false at the top of the config.\n\n",
    );

    let _ = writeln!(out, "{}", head("CONFIGURATION"));
    match config {
        Some((path, exists)) => {
            let note = if exists { "" } else { " (not created yet)" };
            let _ = writeln!(out, "  File: {}{note}", path.display());
        }
        None => out.push_str("  File: ~/.config/sampa2/config.toml\n"),
    }
    out.push_str("  Changes apply live, without a restart. To rebind a shortcut:\n    [keybindings]\n");
    let _ = writeln!(out, "    help = \"Ctrl+Shift+H\"");
    // The bindable config keys, wrapped to the guide's ~80-column width.
    let mut line = String::from("  Actions you can bind:");
    for (i, (_, key, _, _)) in ACTIONS.iter().enumerate() {
        let word = format!(" {key}{}", if i + 1 == ACTIONS.len() { "." } else { "," });
        if line.len() + word.len() > 80 {
            let _ = writeln!(out, "{line}");
            line = String::from("   ");
        }
        line.push_str(&word);
    }
    let _ = writeln!(out, "{line}\n");

    let _ = writeln!(out, "{}", head("MORE"));
    table(
        &mut out,
        &[
            ("sampa2 --help".into(), "Command-line options".into()),
            ("sampa2 help".into(), "This guide".into()),
            ("sampa2 help credits".into(), "Third-party software Sampa is built on".into()),
        ],
    );
    out
}

/// Read `[keybindings]` `key = "chord"` entries from the config file (a tiny hand
/// parser — the shared `sampa-config` doesn't model keybindings). Missing file/section
/// yields no overrides, so the defaults stand.
fn read_keybinding_overrides() -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let Some(path) = config_path() else {
        return out;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return out;
    };
    let mut in_section = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_section = line == "[keybindings]";
            continue;
        }
        if in_section {
            if let Some((k, v)) = line.split_once('=') {
                let k = k.trim();
                let v = v.trim().trim_matches(['"', '\'']);
                if !k.is_empty() {
                    out.insert(k.to_string(), v.to_string());
                }
            }
        }
    }
    out
}

/// The command whose man page to show for an input line: the first whitespace token,
/// with a leading `\` stripped (`\ls`→`ls`) and a leading `sudo`/`command` skipped
/// (`sudo grep …`→`grep`).
/// The caret column within the preedit, in cells: the number of chars before the IME
/// cursor's byte offset (each char = one cell for the ASCII/compose case). With no range
/// winit reports, the caret sits at the end of the composition.
fn preedit_caret_cells(text: &str, range: Option<(usize, usize)>) -> usize {
    match range {
        Some((start, _)) => text.get(..start.min(text.len())).unwrap_or(text).chars().count(),
        None => text.chars().count(),
    }
}

/// Format parsed `gh` commands into the man-panel cheat-sheet (spec-gh-cheatsheet.md §4):
/// each `<SECTION> COMMANDS` header, then name-aligned `  <name>  <desc>` rows, with a blank
/// line between sections. Names are padded to the widest so descriptions line up.
fn gh_cheatsheet_lines(cmds: &[GhCommand]) -> Vec<String> {
    let width = cmds.iter().map(|c| c.name.chars().count()).max().unwrap_or(0);
    let mut lines: Vec<String> = Vec::new();
    let mut section = String::new();
    for c in cmds {
        if c.section != section {
            if !lines.is_empty() {
                lines.push(String::new()); // blank line between sections
            }
            lines.push(format!("{} COMMANDS", c.section));
            section = c.section.clone();
        }
        lines.push(format!("  {:<width$}  {}", c.name, c.desc, width = width));
    }
    lines
}

/// The cargo `Commands:` cheat-sheet as aligned man-panel lines: a `COMMANDS` header then
/// `  <name padded>  <desc>` rows. cargo has no sections (unlike gh), so the list is flat.
fn cargo_cheatsheet_lines(cmds: &[CargoCommand]) -> Vec<String> {
    let width = cmds.iter().map(|c| c.name.chars().count()).max().unwrap_or(0);
    let mut lines = vec!["COMMANDS".to_string()];
    for c in cmds {
        lines.push(format!("  {:<width$}  {}", c.name, c.desc, width = width));
    }
    lines
}

/// The npm command list as aligned man-panel lines: a `COMMANDS` header, then the bare names
/// (npm has no per-command descriptions) laid out in padded columns that fit a nominal 76-col
/// panel — a flat one-per-line list would waste space with 68 short names.
fn npm_cheatsheet_lines(names: &[String]) -> Vec<String> {
    if names.is_empty() {
        return vec!["COMMANDS".to_string()];
    }
    let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    let cols = (76 / (width + 2)).max(1);
    let mut lines = vec!["COMMANDS".to_string()];
    for chunk in names.chunks(cols) {
        let row: String = chunk
            .iter()
            .map(|n| format!("{n:<width$}", width = width))
            .collect::<Vec<_>>()
            .join("  ");
        lines.push(format!("  {}", row.trim_end()));
    }
    lines
}

/// The docker command list as aligned man-panel lines: each section header (upper-cased),
/// then `  <name padded>  <desc>` rows. docker groups its commands under several sections
/// (Common / Management / Swarm / Commands) like gh, but with cargo-style `name  desc` rows.
fn docker_cheatsheet_lines(cmds: &[DockerCommand]) -> Vec<String> {
    let width = cmds.iter().map(|c| c.name.chars().count()).max().unwrap_or(0);
    let mut lines: Vec<String> = Vec::new();
    let mut section = String::new();
    for c in cmds {
        if c.section != section {
            if !lines.is_empty() {
                lines.push(String::new()); // blank line between sections
            }
            lines.push(c.section.to_uppercase());
            section = c.section.clone();
        }
        lines.push(format!("  {:<width$}  {}", c.name, c.desc, width = width));
    }
    lines
}

/// The kubectl command list as aligned man-panel lines: each section header (upper-cased), then
/// `  <name padded>  <desc>` rows. Grouped like docker; kubectl's sections carry qualifiers
/// (`Basic Commands (Beginner)`, `Available Commands`) but render the same way.
fn kubectl_cheatsheet_lines(cmds: &[KubectlCommand]) -> Vec<String> {
    let width = cmds.iter().map(|c| c.name.chars().count()).max().unwrap_or(0);
    let mut lines: Vec<String> = Vec::new();
    let mut section = String::new();
    for c in cmds {
        if c.section != section {
            if !lines.is_empty() {
                lines.push(String::new()); // blank line between sections
            }
            lines.push(c.section.to_uppercase());
            section = c.section.clone();
        }
        lines.push(format!("  {:<width$}  {}", c.name, c.desc, width = width));
    }
    lines
}

/// The helm command list as aligned man-panel lines: each section header (upper-cased), then
/// `  <name padded>  <desc>` rows. helm is pure cobra, so this is almost always a single
/// `Available Commands` section, rendered like docker/kubectl.
fn helm_cheatsheet_lines(cmds: &[HelmCommand]) -> Vec<String> {
    let width = cmds.iter().map(|c| c.name.chars().count()).max().unwrap_or(0);
    let mut lines: Vec<String> = Vec::new();
    let mut section = String::new();
    for c in cmds {
        if c.section != section {
            if !lines.is_empty() {
                lines.push(String::new()); // blank line between sections
            }
            lines.push(c.section.to_uppercase());
            section = c.section.clone();
        }
        lines.push(format!("  {:<width$}  {}", c.name, c.desc, width = width));
    }
    lines
}

/// The aws service/command names as aligned man-panel lines: a `COMMANDS` header, then the
/// bare names (aws lists names only) in padded columns that fit a nominal 76-col panel — same
/// layout as npm, since aws exposes no per-command descriptions.
fn aws_cheatsheet_lines(names: &[String]) -> Vec<String> {
    if names.is_empty() {
        return vec!["COMMANDS".to_string()];
    }
    let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    let cols = (76 / (width + 2)).max(1);
    let mut lines = vec!["COMMANDS".to_string()];
    for chunk in names.chunks(cols) {
        let row: String = chunk
            .iter()
            .map(|n| format!("{n:<width$}", width = width))
            .collect::<Vec<_>>()
            .join("  ");
        lines.push(format!("  {}", row.trim_end()));
    }
    lines
}

/// The sub-command path to drill into, from a typed line whose command is `program`: the
/// leading **non-flag** tokens after it, stopping at the first flag (spec-gh-cheatsheet.md /
/// spec-cargo-cheatsheet.md). `gh` → `[]`; `gh repo view --web` → `["repo","view"]`;
/// `cargo build` → `["build"]`; skips a `sudo` prefix.
fn subcommand_path(line: &str, program: &str) -> Vec<String> {
    let mut found = false;
    let mut path = Vec::new();
    for t in line.split_whitespace() {
        if !found {
            if t.strip_prefix('\\').unwrap_or(t) == program {
                found = true;
            }
            continue; // skip everything up to and including the program token
        }
        if t.starts_with('-') {
            break; // a flag ends the sub-command path
        }
        path.push(t.to_string());
    }
    path
}

/// The `gh` sub-command drill path (thin wrapper over [`subcommand_path`]).
fn gh_subcommands(line: &str) -> Vec<String> {
    subcommand_path(line, "gh")
}

/// The dedicated `Ctrl+Shift+D` enhance view for a command, if it has one — the same
/// dispatch table `Action::EnhancePs` uses (spec-enhance-views.md §2). Returns the view's
/// human name, used to turn a preview refusal into a pointer at the richer view instead
/// of a dead end: several of these commands (`du` above all) were deliberately dropped
/// from `sampa-preview`'s read-only allowlist *because* the view supersedes them.
fn enhance_view_for(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "cd" => "directory tree picker",
        "du" => "disk-usage treemap",
        "free" => "memory gauge",
        "df" => "disk-free gauge",
        "ping" => "latency chart",
        "uptime" => "load gauge",
        "netstat" | "ss" => "connections table",
        "git" => "git status preview",
        "ps" => "ps decorator",
        _ => return None,
    })
}

fn first_command_token(line: &str) -> &str {
    let mut it = line.split_whitespace();
    let first = it.next().unwrap_or("");
    let first = first.strip_prefix('\\').unwrap_or(first);
    match first {
        "" | "sudo" | "command" => it.next().unwrap_or(""),
        t => t,
    }
}

// --- URL link-preview (opt-in second network surface — docs/spec-url-preview.md) ------------

/// The first `http(s)` URL on the line: a bare URL token, or the argument of a fetch-like
/// command (curl/wget/open/xdg-open). Returns `None` if there's nothing to preview.
fn detect_url(line: &str) -> Option<String> {
    for tok in line.split_whitespace() {
        let t = tok.trim_matches(|c| c == '\'' || c == '"');
        let l = t.to_ascii_lowercase();
        if l.starts_with("http://") || l.starts_with("https://") {
            return Some(t.to_string());
        }
    }
    None
}

/// The native URL-preview fetcher: the one place this build opens a socket for a preview.
/// Mirrors origin's bridge — http(s) only, a byte cap, a timeout, a manual re-vetted redirect
/// loop, and the SSRF IP-vet inside [`GuardedResolver`] so ureq connects to exactly the vetted
/// IPs (closing the DNS-rebind window). Only reached when `[url_preview] enabled = true`.
struct GuardedFetch {
    max_bytes: u64,
    timeout: std::time::Duration,
    max_redirects: u8,
}

/// A ureq resolver that hands back only vetted, globally-routable addresses (rejecting if any
/// resolved IP is non-public) — the SSRF guard, applied at connect time on every hop.
struct GuardedResolver;

impl ureq::Resolver for GuardedResolver {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<std::net::SocketAddr>> {
        use std::io::{Error, ErrorKind};
        use std::net::ToSocketAddrs;
        let addrs: Vec<std::net::SocketAddr> = netloc.to_socket_addrs()?.collect();
        if addrs.is_empty() {
            return Err(Error::new(ErrorKind::Other, "host did not resolve"));
        }
        if let Some(bad) = addrs.iter().find(|a| !sampa_urlpreview::ip_is_public(a.ip())) {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                format!("refusing to connect to a non-public address ({})", bad.ip()),
            ));
        }
        Ok(addrs)
    }
}

impl Fetch for GuardedFetch {
    fn get(&self, url: &str) -> Result<Fetched, String> {
        let agent = ureq::AgentBuilder::new()
            .timeout(self.timeout)
            .redirects(0)
            .resolver(GuardedResolver)
            .build();
        let mut current = url.to_string();
        for _ in 0..=self.max_redirects {
            sampa_urlpreview::http_host(&current)?; // http(s)-only per hop
            let follow = |resp: ureq::Response| -> Result<String, String> {
                let loc = resp.header("location").ok_or("redirect without Location")?;
                sampa_urlpreview::resolve_url(&resp.get_url().to_string(), loc)
                    .ok_or_else(|| "redirect to a non-http(s) target".to_string())
            };
            match agent.get(&current).call() {
                Ok(resp) if (300..400).contains(&resp.status()) => current = follow(resp)?,
                Ok(resp) => {
                    let content_type = resp.header("content-type").map(str::to_string);
                    let final_url = resp.get_url().to_string();
                    let mut body = Vec::new();
                    use std::io::Read;
                    resp.into_reader()
                        .take(self.max_bytes)
                        .read_to_end(&mut body)
                        .map_err(|e| format!("read error: {e}"))?;
                    return Ok(Fetched { final_url, content_type, body });
                }
                Err(ureq::Error::Status(code, resp)) if (300..400).contains(&code) => {
                    current = follow(resp)?
                }
                Err(ureq::Error::Status(code, _)) => return Err(format!("HTTP {code}")),
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("too many redirects".into())
    }
}

/// Format a [`Preview`] into the read-only card text shown in the AI overlay. Image resources
/// show a note; the preview image (if any) is listed as a URL — inline image is deferred on the
/// native build (no unguarded webview here, but the wgpu blit is a separate follow-up).
fn format_preview(p: &Preview) -> String {
    let mut out = String::new();
    if let Some(t) = &p.title {
        out.push_str(t);
        out.push('\n');
    }
    if let Some(s) = &p.site_name {
        out.push_str(s);
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    if let Some(d) = p.description.as_ref().or(p.text_snippet.as_ref()) {
        out.push_str(d);
        out.push('\n');
    } else if p.kind == PreviewKind::Image {
        out.push_str("(image)\n");
    } else if p.title.is_none() {
        out.push_str("(no preview text)\n");
    }
    let img = if p.kind == PreviewKind::Image { Some(&p.url) } else { p.image_url.as_ref() };
    if let Some(i) = img {
        out.push_str(&format!("\n🖼 {i}"));
    }
    out.trim_end().to_string()
}

/// Extract the command at the shell prompt directly from the grid `snap`: the text on the
/// cursor's row up to the cursor column, with the prompt stripped. Reading up to the cursor
/// (not the whole row) yields exactly what pressing Enter would run — it captures paste,
/// history recall, and an *accepted* autosuggestion (all leave the cursor at the command's
/// end), while excluding an unaccepted grey autosuggestion (drawn after the cursor).
///
/// Prototype limitation: single-row only (a command that wraps is read from its last row),
/// and mid-line edits read only up to the cursor. The robust version keys off OSC 133
/// shell-integration markers instead of a prompt heuristic.
fn command_from_grid(snap: &Snapshot) -> String {
    let Some((r, c)) = snap.cursor_rc else {
        return String::new();
    };
    if r >= snap.rows {
        return String::new();
    }
    let end = c.min(snap.cols);
    let row: String = (0..end).map(|x| snap.cell(r, x).c).collect();
    strip_prompt(&row)
}

/// The command at the prompt. Prefers the exact OSC 133 command-start (`cmd_start`, in
/// grid coordinates) when the shell provides it — reading from there to the cursor across
/// wrapped rows, no prompt guessing. Falls back to the [`command_from_grid`] heuristic when
/// there's no shell integration or the marker is stale (e.g. output scrolled it off).
fn command_at_prompt(snap: &Snapshot, cmd_start: Option<(i32, usize)>) -> String {
    if let (Some((cr, cc)), Some((l0, c0))) = (snap.cursor_rc, cmd_start) {
        let sr = l0 + snap.offset; // grid line → display row (see build_snapshot)
        if sr >= 0 && (sr as usize) <= cr && cr < snap.rows {
            return grid_text_between(snap, (sr as usize, c0), (cr, cc));
        }
    }
    command_from_grid(snap)
}

/// The command at the prompt inside a tmux pane: the cursor's row from the pane's left edge
/// (`pane_left`) up to the cursor, prompt stripped. tmux draws its panes side by side on
/// one grid, so reading from column 0 would prepend whatever a pane to the left shows.
/// There is no OSC 133 here — tmux does not forward the marks — so this is always the
/// prompt heuristic, as [`command_from_grid`] is without shell integration.
fn command_in_pane(snap: &Snapshot, pane_left: usize) -> String {
    let Some((r, c)) = snap.cursor_rc else {
        return String::new();
    };
    if r >= snap.rows || c <= pane_left {
        return String::new();
    }
    let end = c.min(snap.cols);
    let row: String = (pane_left..end).map(|x| snap.cell(r, x).c).collect();
    strip_prompt(&row)
}

/// The command at the prompt, whether the shell owns the screen or tmux does.
///
/// tmux always runs on the alternate screen, which on its own reads as "a full-screen app
/// owns the screen — no prompt to read". With `pane` (the attached tmux client's current
/// pane, see [`tmux_pane_of`]) the prompt is read inside that pane instead; a pane that is
/// itself on its alternate screen (vim in the pane) or in copy mode has no prompt either.
/// The OSC 133 `cmd_start` is ignored under tmux: it was recorded before tmux took over
/// and points at the outer shell's prompt, not the pane's.
fn prompt_command<L: EventListener>(
    term: &Term<L>,
    theme: &Theme,
    cmd_start: Option<(i32, usize)>,
    pane: Option<&TmuxPane>,
) -> String {
    let snap = || build_snapshot(term, theme, cursor_style_of(term), true);
    match pane {
        Some(p) if p.busy => String::new(),
        Some(p) => command_in_pane(&snap(), p.left),
        None if term.mode().contains(TermMode::ALT_SCREEN) => String::new(),
        None => command_at_prompt(&snap(), cmd_start),
    }
}

/// How long a `tmux list-clients` query may take. It answers in a few milliseconds; this
/// is a backstop against a wedged server, and it runs on the UI thread, so it is short.
const TMUX_QUERY_TIMEOUT_MS: u64 = 400;

/// What sampa needs to know about the tmux pane the user is looking at.
#[derive(Debug, Clone, PartialEq)]
struct TmuxPane {
    /// `#{pane_current_path}` — the pane's shell's directory, which `/proc/<pid>/cwd` of
    /// the tmux *client* (sampa's child) is not: that is wherever tmux was started.
    cwd: String,
    /// `#{pane_left}` — the pane's first column on the grid.
    left: usize,
    /// The pane is on its own alternate screen or in copy mode: no prompt to read.
    busy: bool,
}

/// The `-F` format for [`parse_tmux_clients`]. The path goes last so a tab inside it
/// survives the split.
const TMUX_CLIENT_FORMAT: &str =
    "#{client_pid}\t#{pane_left}\t#{alternate_on}\t#{pane_in_mode}\t#{pane_current_path}";

/// Pick `client`'s line out of `tmux list-clients -F TMUX_CLIENT_FORMAT` output.
fn parse_tmux_clients(out: &str, client: u32) -> Option<TmuxPane> {
    out.lines().find_map(|line| {
        let mut f = line.splitn(5, '\t');
        if f.next()?.parse::<u32>().ok()? != client {
            return None;
        }
        let left = f.next()?.parse().ok()?;
        let alt = f.next()? == "1";
        let in_mode = f.next()? == "1";
        let cwd = f.next()?.to_string();
        Some(TmuxPane { cwd, left, busy: alt || in_mode })
    })
}

/// The terminal's foreground process group: field 8 (`tpgid`) of `/proc/<pid>/stat`. The
/// fields are counted after the last `)`, since `comm` may itself contain spaces and
/// parentheses (the tmux client's is `tmux: client`).
fn stat_tpgid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // state ppid pgrp session tty_nr tpgid
    let tpgid: i64 = rest.split_whitespace().nth(5)?.parse().ok()?;
    u32::try_from(tpgid).ok().filter(|&p| p > 0)
}

/// The socket a tmux client talks to, from its argv the way tmux itself resolves it:
/// `-S path` wins, else `-L name` (default `default`) under `$TMUX_TMPDIR` (default `/tmp`)
/// `/tmux-<uid>/`. Options cluster getopt-style (`-uL name`, `-Lname`); parsing stops at
/// the first non-option word, which is the tmux command.
fn tmux_socket(argv: &[String], tmpdir: Option<&str>, uid: u32) -> std::path::PathBuf {
    let (mut label, mut path) = (None::<String>, None::<String>);
    let mut args = argv.iter().skip(1);
    while let Some(a) = args.next() {
        if a == "--" || !a.starts_with('-') || a.len() < 2 {
            break;
        }
        for (i, ch) in a.char_indices().skip(1) {
            if !"cfLST".contains(ch) {
                continue; // a flag without an argument (-2, -u, -v, …)
            }
            let inline = &a[i + ch.len_utf8()..];
            let val = if inline.is_empty() { args.next().cloned() } else { Some(inline.to_string()) };
            match ch {
                'L' => label = val,
                'S' => path = val,
                _ => {}
            }
            break; // the rest of this word, if any, was the argument
        }
    }
    if let Some(p) = path {
        return p.into();
    }
    let dir = tmpdir.filter(|d| !d.is_empty()).unwrap_or("/tmp");
    std::path::Path::new(dir)
        .join(format!("tmux-{uid}"))
        .join(label.as_deref().unwrap_or("default"))
}

/// Run `cmd` with stdout captured, killing it if it has not finished in `timeout_ms`.
/// `None` when it cannot be spawned or runs out of time.
fn run_bounded(mut cmd: std::process::Command, timeout_ms: u64) -> Option<String> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let Some(mut out) = child.stdout.take() else {
        let _ = child.kill();
        return None;
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    match rx.recv_timeout(std::time::Duration::from_millis(timeout_ms)) {
        Ok(t) => {
            let _ = child.wait();
            Some(t)
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

/// The tmux pane the user is looking at, when the program in the foreground of sampa's
/// pty — the child `shell_pid` or something it started — is a tmux client.
///
/// Costs two small `/proc` reads when it is not tmux, which is the common case. When it is,
/// asks that client's own server (the same binary, via `/proc/<pid>/exe`, so the protocol
/// versions match) with `list-clients`, and keeps the line whose `client_pid` is the
/// foreground process. Read-only: `list-clients` changes nothing, and no shell is involved.
fn tmux_pane_of(shell_pid: u32) -> Option<TmuxPane> {
    let fg = stat_tpgid(&std::fs::read_to_string(format!("/proc/{shell_pid}/stat")).ok()?)?;
    let comm = std::fs::read_to_string(format!("/proc/{fg}/comm")).ok()?;
    if !comm.trim_end().starts_with("tmux") {
        return None;
    }
    let argv: Vec<String> = std::fs::read(format!("/proc/{fg}/cmdline"))
        .ok()?
        .split(|&b| b == 0)
        .filter(|w| !w.is_empty())
        .map(|w| String::from_utf8_lossy(w).into_owned())
        .collect();
    let environ = std::fs::read(format!("/proc/{fg}/environ")).unwrap_or_default();
    let tmpdir = environ
        .split(|&b| b == 0)
        .find_map(|kv| kv.strip_prefix(b"TMUX_TMPDIR="))
        .map(|v| String::from_utf8_lossy(v).into_owned());
    let uid = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(format!("/proc/{fg}")).ok()?.uid()
    };
    let socket = tmux_socket(&argv, tmpdir.as_deref(), uid);
    let exe = std::fs::read_link(format!("/proc/{fg}/exe"))
        .unwrap_or_else(|_| std::path::PathBuf::from("tmux"));
    let mut cmd = std::process::Command::new(exe);
    cmd.env_remove("TMUX")
        .arg("-S")
        .arg(&socket)
        .args(["list-clients", "-F", TMUX_CLIENT_FORMAT]);
    parse_tmux_clients(&run_bounded(cmd, TMUX_QUERY_TIMEOUT_MS)?, fg)
}

/// Read the whole terminal buffer — scrollback history *and* the active screen — as plain
/// text, one grid line per output line, control cells collapsed to spaces and trailing
/// pad-space trimmed. Feeds [`decorate_scrollback`], which finds the `ps` header itself, so
/// we hand it everything above the cursor: a `ps aux` header sits ~300 rows up, off the
/// visible screen, so a visible-only read would miss it (spec-ps-native-1a.md §4).
fn scrape_scrollback<L: EventListener>(term: &Term<L>) -> String {
    let grid = term.grid();
    let cols = grid.columns();
    let top = grid.topmost_line().0;
    let bottom = grid.screen_lines() as i32 - 1;
    let mut out = String::new();
    for line in top..=bottom {
        let row = &grid[Line(line)];
        let mut s = String::with_capacity(cols);
        for c in 0..cols {
            let ch = row[Column(c)].c;
            s.push(if ch == '\0' || ch.is_control() { ' ' } else { ch });
        }
        out.push_str(s.trim_end());
        out.push('\n');
    }
    out
}

/// Restore the closing `]` that the tty cut off a kernel thread's COMMAND.
///
/// `ps aux` truncates COMMAND to the terminal width when writing to a tty, so a long kernel
/// thread (`[kworker/R-rcu_gp]`) loses its `]` in the scrape — defeating the decorator's
/// `[...]` bracket test and leaving hundreds of kernel threads unfolded (on a width-80 tty,
/// only ~1 in 4 keep their `]`). When a row's COMMAND (field 11) opens with `[` but the
/// line doesn't close it, append `]` so the decorator folds it. Only a bracketed COMMAND
/// triggers this — userland argv[0] never starts with `[` — and a folded row is never
/// displayed, so the mid-name cut never shows.
fn repair_truncated_kernel(line: &str) -> std::borrow::Cow<'_, str> {
    let t = line.trim_end();
    if t.ends_with(']') {
        return std::borrow::Cow::Borrowed(line);
    }
    if t.split_whitespace().nth(10).is_some_and(|c| c.starts_with('[')) {
        std::borrow::Cow::Owned(format!("{t}]"))
    } else {
        std::borrow::Cow::Borrowed(line)
    }
}

/// Colour for a `%CPU`/`%MEM` cell (spec §7). An elided zero (`–`) is muted; otherwise the
/// value picks a band, falling back to `fg` under 1 % or when colour is suppressed.
fn heat_band(value: f32, elided: bool, no_color: bool, fg: [u8; 3], muted: [u8; 3]) -> [u8; 3] {
    if elided {
        muted
    } else if no_color || value < 1.0 {
        fg
    } else if value < 5.0 {
        HEAT_GREEN
    } else if value < 10.0 {
        HEAT_YELLOW
    } else {
        HEAT_RED
    }
}

/// Row indices in display order for the live sort (spec §5): the printed `ps` sequence, or
/// CPU/MEM descending / PID ascending. Ties break on the original position so a re-sort is
/// stable and reversible back to `Order`.
fn ps_sort_order(rows: &[sampa_ps_decorate::QuietRow], sort: PsSort) -> Vec<usize> {
    let mut order: Vec<usize> = (0..rows.len()).collect();
    match sort {
        PsSort::Order => {}
        PsSort::Cpu => {
            order.sort_by(|&a, &b| rows[b].cpu_val.total_cmp(&rows[a].cpu_val).then(a.cmp(&b)))
        }
        PsSort::Mem => {
            order.sort_by(|&a, &b| rows[b].mem_val.total_cmp(&rows[a].mem_val).then(a.cmp(&b)))
        }
        PsSort::Pid => order.sort_by_key(|&i| rows[i].pid.parse::<u64>().unwrap_or(0)),
    }
    order
}

/// The widest `whatis` output we ask for. `whatis` truncates its own descriptions to
/// `COLUMNS` and marks the cut with `...`, so without this a description arrives already
/// shortened — at the default 80 it cuts python3's at "object-oriented programmi...", and
/// the panel would then show an ellipsis with room to spare. Measured, not assumed.
const WHATIS_COLUMNS: &str = "400";
/// How long to wait for the whole `whatis` batch. One call over the 134 unique names of an
/// 832-process `ps aux` measured 17 ms, so this is a backstop against a wedged mandb, not a
/// budget anyone should reach.
const WHATIS_TIMEOUT_MS: u64 = 1500;
/// Cap on how many names one batch asks about — a bound on a list built from scrollback
/// text, which a process can put anything it likes into.
const WHATIS_MAX_NAMES: usize = 512;

/// The name to look a process up under, for a row that still has a live pid.
///
/// `/proc/<pid>/comm` is the kernel's own name for the process, and the reason this is
/// tried first is the whole reason the column works at all: the scraped `COMMAND` carries
/// `ps`'s width truncation, so `/usr/lib/systemd/systemd` arrives as `/usr/lib/syst` and
/// its "basename" is `syst` — a lookup for nothing. Observed: at the width a default
/// window produces, almost every row was undescribable from the command text alone.
///
/// It is read-only and local, no process spawned. A pid from the scrollback may of course
/// be dead or reused by now; a dead one simply reads nothing and falls back, and a reused
/// one is the assumption this panel already makes everywhere — `k` composes a `kill` for
/// these same pids.
fn comm_name(pid: &str) -> Option<String> {
    if !pid.chars().all(|c| c.is_ascii_digit()) || pid.is_empty() || pid.len() > 7 {
        return None;
    }
    let raw = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    clean_name(raw.trim())
}

/// The name to look a process up under: `/proc/<pid>/comm` where that is readable, else
/// the basename of the command word (spec §5).
fn lookup_name(pid: &str, command: &str) -> Option<String> {
    comm_name(pid).or_else(|| whatis_name(command))
}

/// The name to look a process up under: the basename of its command word.
///
/// Returns `None` rather than a doubtful name, because the result is passed to another
/// program. `ps` output is not trustworthy input — a process controls its own `argv[0]`,
/// so this is the boundary where "whatever was printed" has to become "a name safe to
/// hand to `whatis`". Only `[A-Za-z0-9._+-]` survives, which is wider than any real
/// command name and still contains no shell metacharacter, no path separator and no
/// whitespace. Leading dashes go too: a login shell prints as `-zsh`, and `whatis` would
/// read that as an option (it does — the batch fails outright, which is how this was
/// found), so `--` alone is not enough.
fn whatis_name(command: &str) -> Option<String> {
    let word = command.split_whitespace().next()?;
    // Kernel threads print bracketed. They have no manual page, and taking a basename of
    // `[kworker/13:2]` yields `13` — a lookup for nothing. They are folded out of the
    // table long before this, so refusing them here just keeps the batch clean.
    if word.starts_with('[') {
        return None;
    }
    // `ps` prints some daemons as `name: status...`.
    let base = word.rsplit('/').next()?.split(':').next()?;
    clean_name(base)
}

/// The shared gate on anything that becomes an argument to `whatis`: a leading `-` is
/// stripped (a login shell prints as `-zsh`, which `whatis` reads as an option — the batch
/// then dies with `invalid option -- 'z'`, so `--` alone is not enough), and the result
/// must be a plain name. The permitted set is wider than any real command name and still
/// holds no shell metacharacter, path separator or whitespace.
fn clean_name(s: &str) -> Option<String> {
    let s = s.trim().trim_start_matches('-');
    if s.is_empty() || s.len() > 64 {
        return None;
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
        .then(|| s.to_string())
}

/// Parse `whatis` output into name → one-line description.
///
/// Each line reads `name (section)  - description`, and a page may list aliases as
/// `name1, name2 (1) - description`. Two things make this more than a `split`:
///
/// * **The output is sorted, not in the order asked.** Verified: asking `zsh bash node`
///   answers `bash`, `node`, `zsh`. So this keys by name; zipping by position would
///   attach descriptions to the wrong processes.
/// * **A name can appear several times**, once per manual section — `passwd` answers for
///   (1), (1ssl) and (5). The first wins, which is section 1, the executable: for a
///   process that is the right one of the three.
///
/// Pages with no summary render as `(unknown subject)`; those are dropped, so the column
/// is blank rather than filled with a string that says nothing.
fn parse_whatis(out: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for line in out.lines() {
        let Some((lhs, desc)) = line.split_once(" - ") else {
            continue;
        };
        let desc = desc.trim();
        if desc.is_empty() || desc == "(unknown subject)" {
            continue;
        }
        // `lhs` is `name (section)`, or `name1, name2 (section)` for an aliased page.
        let names = lhs.split('(').next().unwrap_or("");
        for n in names.split(',') {
            let n = n.trim();
            if !n.is_empty() {
                map.entry(n.to_string()).or_insert_with(|| desc.to_string());
            }
        }
    }
    map
}

/// Look every distinct process name up in the system's `whatis` database, in one call.
///
/// Read-only and bounded, like every other external command here: no shell, an explicit
/// `--` before the names, a timeout, and a cap on how many are asked about. Returns an
/// empty map when `whatis` is missing or mandb is unbuilt — the column then renders blank,
/// which is the honest answer and not an error worth a message.
fn ps_describe(rows: &[(String, String)]) -> std::collections::HashMap<String, String> {
    let mut names: Vec<String> =
        rows.iter().filter_map(|(pid, cmd)| lookup_name(pid, cmd)).collect();
    names.sort();
    names.dedup();
    names.truncate(WHATIS_MAX_NAMES);
    if names.is_empty() {
        return std::collections::HashMap::new();
    }
    let mut cmd = std::process::Command::new("whatis");
    // Unknown names go to stderr one line each ("foo: nothing appropriate."); that is the
    // normal case, not a failure, so `run_bounded` drops stderr rather than reading it.
    cmd.env("COLUMNS", WHATIS_COLUMNS).env("MANWIDTH", WHATIS_COLUMNS).arg("--").args(&names);
    // `None`: no man-db on this system, or a wedged mandb.
    match run_bounded(cmd, WHATIS_TIMEOUT_MS) {
        Some(text) => parse_whatis(&text),
        None => std::collections::HashMap::new(),
    }
}

/// Below this many columns the `DESC` column is dropped entirely (spec §5), the same
/// step-down-a-level rule §8 applies to bars and the inspector. It is a constant rather
/// than an `[enhance]` setting because the thresholds live in `sampa-config`, which is a
/// different repository — adding one there is a change this build cannot make alone.
///
/// It matches `min_width_bars` deliberately. A first attempt put it at 140, which could
/// never fire: the 1c inspector takes over at 120 and draws its own rows, so the flat
/// table only ever runs *below* that — a threshold above it describes a state that does
/// not exist. Descriptions therefore arrive with the bars, and anyone who prefers the flat
/// table at any width can pin it with `ps = bars` under `[enhance]`.
const PS_MIN_WIDTH_DESC: u16 = 100;
/// The narrowest `DESC` worth drawing, and the most it may take. Under the floor a
/// description is cut to nothing useful, so the column is dropped instead.
const PS_DESC_MIN: usize = 14;
const PS_DESC_MAX: usize = 40;
/// Split the width left after the fixed columns between `COMMAND` and `DESC`.
///
/// `DESC` is the one that yields: it takes a third of what is going spare, capped at
/// [`PS_DESC_MAX`], and if that comes to less than [`PS_DESC_MIN`] it gets nothing and the
/// column is not drawn at all. Returns `(command, desc)`, where `desc == 0` means "no
/// column".
///
/// **The single space between the two columns is paid for here**, so a drawn pair sums to
/// `budget - 1` and a dropped one to the whole `budget`. Leaving that space out is not a
/// cosmetic slip. The row then comes to one column more than the panel holds, and the panel
/// wraps on *word* boundaries rather than clipping — so a one-column overrun drops the
/// description's whole last word to column 0 of the next line, which looks like a layout
/// collapse rather than an off-by-one. 0.20.0 shipped with exactly that.
///
/// `COMMAND` needs no floor of its own. Taking a third leaves it two thirds, and a `DESC`
/// wide enough to draw at all needs `budget >= 3 * PS_DESC_MIN`, so `COMMAND` is never left
/// under twice that — comfortably more than any floor worth writing. A first version did
/// carry one, at 24 columns; it could not be made to bind, and a guard whose removal no
/// test can observe is decoration, so it is gone rather than kept for reassurance.
fn desc_split(budget: usize) -> (usize, usize) {
    let desc = (budget.saturating_sub(1) / 3).min(PS_DESC_MAX);
    if desc < PS_DESC_MIN {
        return (budget, 0);
    }
    (budget - 1 - desc, desc)
}

/// Which way a keyboard step moves the flat `ps` table's selection (spec §5).
///
/// The grouped inspector walks a list of *visual lines* — headers and rows interleaved,
/// with collapse folding rows in and out — so its stepping lives in `ps_inspector_key`.
/// The flat table has only rows, in whatever order the live sort put them, so its stepping
/// is plain arithmetic over one index and can be a pure function.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PsStep {
    Up,
    Down,
    PageUp,
    PageDown,
    First,
    Last,
}

/// Move the flat table's selection, clamped to `0..n`.
///
/// Nothing wraps. A table is a list with two ends, not a ring: wrapping from the last row
/// to the first would move the selection the length of the table on a key that means "one
/// further down", and `k` composes a `kill` for whatever is selected — so a surprise jump
/// here is not merely disorienting. An empty table pins the selection at 0.
fn ps_step(sel: usize, n: usize, page: usize, step: PsStep) -> usize {
    let last = n.saturating_sub(1);
    // One clamp, at the end, rather than a `.min(last)` per downward arm as well: the
    // trailing one subsumes those, and a guard whose removal no test can observe is
    // decoration. It also catches a selection left over from a longer table, which a
    // per-arm clamp on the downward steps alone would not.
    match step {
        PsStep::Up => sel.saturating_sub(1),
        PsStep::Down => sel + 1,
        PsStep::PageUp => sel.saturating_sub(page),
        PsStep::PageDown => sel + page,
        PsStep::First => 0,
        PsStep::Last => last,
    }
    .min(last)
}

/// The smallest window start that keeps `sel` visible, given the window currently starts at
/// `start` and shows `visible` rows of `total`.
///
/// Minimal scroll rather than the inspector's recentring: this table runs to hundreds of
/// rows and is read by scanning, so a view that jumps by half a screen on every arrow key
/// loses the reader's place. The window therefore moves only when the selection would
/// otherwise leave it, and then by exactly enough.
fn scroll_into_view(sel: usize, start: usize, visible: usize, total: usize) -> usize {
    if visible == 0 || total == 0 {
        return 0;
    }
    // Never leave a gap at the bottom when there are rows above that could fill it.
    // Clamping the *incoming* start is what does the work: a window left beyond the end
    // by a resize or a shorter result set must be pulled back, or the last page shows a
    // gap. The outgoing value needs no clamp of its own — `sel + 1 - visible` is at most
    // `total - visible`, and the `sel < start` branch is below a start already clamped.
    let max_start = total.saturating_sub(visible);
    let start = start.min(max_start);
    if sel < start {
        sel
    } else if sel >= start + visible {
        sel + 1 - visible
    } else {
        start
    }
}

/// Where the selected row lands after the display order changes — its position in `order`,
/// or 0 if it is no longer there.
///
/// `ps_sel` is a position in the *displayed* order, not a row identity, and `c`/`m`/`p`
/// reorder the whole table without re-running `ps`. Holding the position across a re-sort
/// would silently move the selection to a different process: the same defect the disk-usage
/// marker had across a relayout (spec-du-rings.md §5), and worse here, because `k` composes
/// a `kill` for whatever is selected and `y` copies its pid.
fn ps_resel(order: &[usize], row: Option<usize>) -> usize {
    let Some(row) = row else { return 0 };
    order.iter().position(|&i| i == row).unwrap_or(0)
}

/// Shell-quote a `cd` argument (spec-cd-tree-picker.md §5): a "safe" path (only characters
/// that never need quoting) passes through; anything else is single-quoted with embedded
/// single quotes escaped as `'\''`. Purely for composing text at the prompt — never run.
fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "._/-+@%=:,".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Char-index spans `(start, end)` of the first `n` whitespace-delimited fields in `line`.
/// `ps aux` output is ASCII in columnar form, so a char index equals its grid cell column —
/// letting the in-place decorator recolour exactly the `%CPU`/`%MEM`/`VSZ` cells.
fn field_spans(line: &str, n: usize) -> Vec<(usize, usize)> {
    let chars: Vec<char> = line.chars().collect();
    let mut spans = Vec::with_capacity(n);
    let mut i = 0;
    while i < chars.len() && spans.len() < n {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        if i > start {
            spans.push((start, i));
        }
    }
    spans
}

/// Format an elapsed-seconds count compactly for the inspector detail pane (spec §6):
/// `45s` · `12m` · `3h07m` · `2d05h`.
fn fmt_etime(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, (secs % 86400) / 3600, (secs % 3600) / 60);
    if d > 0 {
        format!("{d}d{h:02}h")
    } else if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{secs}s")
    }
}

/// Map the config's `[enhance] ps` level to the decorator's [`Level`].
fn ps_level(p: sampa_config::PsEnhance) -> Level {
    match p {
        sampa_config::PsEnhance::Off => Level::Off,
        sampa_config::PsEnhance::Quiet => Level::Quiet,
        sampa_config::PsEnhance::Bars => Level::Bars,
        sampa_config::PsEnhance::Inspector => Level::Inspector,
    }
}

/// Truncate to `max` characters, marking a cut with a trailing `…` (never mid-grapheme by
/// byte). Returns the string unchanged when it already fits.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let keep: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{keep}…")
}

/// Concatenate grid text from `(start_row, start_col)` up to `(end_row, end_col)`,
/// spanning full-width intermediate rows (a wrapped command). Trailing pad-spaces trimmed.
fn grid_text_between(snap: &Snapshot, start: (usize, usize), end: (usize, usize)) -> String {
    let (sr, sc) = start;
    let (er, ec) = end;
    if sr > er || sr >= snap.rows {
        return String::new();
    }
    let er = er.min(snap.rows - 1);
    let mut s = String::new();
    for r in sr..=er {
        let c0 = if r == sr { sc } else { 0 };
        let c1 = if r == er { ec } else { snap.cols };
        for c in c0.min(snap.cols)..c1.min(snap.cols) {
            s.push(snap.cell(r, c).c);
        }
    }
    s.trim().to_string()
}

/// Strip a shell prompt prefix, returning the command that follows it. Tries dedicated
/// prompt glyphs first (they almost never appear inside a command), then the classic
/// `$`/`#`/`%` sigils; falls back to the whole (trimmed) row. Heuristic — the exact path
/// is OSC 133 (see [`command_at_prompt`]).
fn strip_prompt(row: &str) -> String {
    for m in ["❯ ", "➜ ", "» ", "▶ "] {
        if let Some(i) = row.rfind(m) {
            return row[i + m.len()..].trim().to_string();
        }
    }
    for m in ["$ ", "# ", "% "] {
        if let Some(i) = row.rfind(m) {
            return row[i + m.len()..].trim().to_string();
        }
    }
    row.trim().to_string()
}

/// Start index of the visible window so `idx` stays on screen (centered when possible).
fn palette_window(idx: usize, total: usize, visible: usize) -> usize {
    if total <= visible {
        0
    } else {
        idx.saturating_sub(visible / 2).min(total - visible)
    }
}

/// Next match index when stepping (wrapping) over `n` matches (`n` ≥ 1).
fn search_step_index(idx: usize, n: usize, forward: bool) -> usize {
    if forward {
        (idx + 1) % n
    } else {
        (idx + n - 1) % n
    }
}

/// The match to select after a query change: the first whose start line is at or
/// below the current viewport top, else the last (`starts` non-empty, sorted asc).
fn nearest_match_index(starts: &[i32], view_top: i32) -> usize {
    starts
        .iter()
        .position(|&l| l >= view_top)
        .unwrap_or(starts.len().saturating_sub(1))
}

/// The search-bar line: `/<query>` + a caret + a counter (or "no matches").
fn format_search_bar(query: &str, matches: usize, idx: usize) -> String {
    let tail = if query.is_empty() {
        String::new()
    } else if matches == 0 {
        "   no matches".to_string()
    } else {
        format!("   {}/{}", idx + 1, matches)
    };
    format!("  /{}\u{2582}{}", query, tail)
}

/// A compact tab-bar label: `<n>: <title>`, blank titles shown as "shell",
/// long titles truncated with an ellipsis.
fn tab_label(title: &str, i: usize) -> String {
    let t = title.trim();
    let t = if t.is_empty() { "shell" } else { t };
    let mut short: String = t.chars().take(18).collect();
    if t.chars().count() > 18 {
        short.push('…');
    }
    format!("{}: {}", i + 1, short)
}

impl App {
    fn cell_metrics(&self) -> (f32, f32) {
        self.gfx
            .as_ref()
            .map(|g| (g.r.cell_w, g.r.line_h))
            .unwrap_or((FONT_SIZE * 0.6, LINE_HEIGHT))
    }

    fn cell_at(&self, x: f64, y: f64) -> (usize, usize, Side) {
        let (cw, lh) = self.cell_metrics();
        let top = top_offset(self.sessions.len());
        let fx = (x as f32 - PAD) / cw;
        let col = (fx.max(0.0).floor() as usize).min(self.cols.saturating_sub(1) as usize);
        let row = (((y as f32 - top) / lh).max(0.0).floor() as usize)
            .min(self.rows.saturating_sub(1) as usize);
        let side = if fx - fx.floor() > 0.5 { Side::Right } else { Side::Left };
        (col, row, side)
    }

    fn term_mode(&self) -> TermMode {
        self.state.lock().map(|g| *g.term.mode()).unwrap_or(TermMode::NONE)
    }

    /// Report a mouse event to the app if it enabled mouse mode. Returns whether it did.
    fn report_mouse(&mut self, cb_base: u8, pressed: bool, motion: bool) -> bool {
        let mode = self.term_mode();
        let m = self.modifiers;
        match mouse_report(
            mode,
            cb_base,
            self.mouse_col,
            self.mouse_row,
            pressed,
            motion,
            m.shift_key(),
            m.alt_key(),
            m.control_key(),
        ) {
            Some(bytes) => {
                self.pty_write(&bytes);
                true
            }
            None => false,
        }
    }

    fn on_cursor_moved(&mut self, x: f64, y: f64) {
        self.mouse_px = x;
        self.mouse_py = y;
        // Divider-resize drag: while a divider is grabbed, follow the cursor, re-sizing the two
        // panes it separates. Takes precedence over grid/selection handling.
        if let Some(i) = self.div_drag {
            let (w, h) = self
                .window
                .as_ref()
                .map(|win| (win.inner_size().width as f32, win.inner_size().height as f32))
                .unwrap_or((1.0, 1.0));
            self.drag_divider_to(i, x, y, w, h);
            return;
        }
        // Tab-reorder drag: while a tab is grabbed, moving the cursor over another tab's
        // segment slides the grabbed tab there (live). Takes precedence over grid handling.
        if let Some(from) = self.tab_drag {
            let w = self.window.as_ref().map(|win| win.inner_size().width as f32).unwrap_or(1.0);
            if let Some(to) = tab_bar_hit(x, w, self.sessions.len()) {
                if to != from {
                    self.reorder_tab(from, to);
                    self.tab_drag = Some(to);
                }
            }
            return;
        }
        // The `du` rings view is modal and reads out the sector under the pointer, so it
        // takes the motion instead of the grid (no selection or mouse reporting beneath it).
        if self.du_on && self.du_rings {
            self.du_hover_at(x as f32, y as f32);
            return;
        }
        let (col, row, side) = self.cell_at(x, y);
        let moved = col != self.mouse_col || row != self.mouse_row;
        self.mouse_col = col;
        self.mouse_row = row;
        if moved {
            self.update_link_hover();
        }

        // Shift forces local selection even when the app grabs the mouse.
        if !self.modifiers.shift_key() {
            let mode = self.term_mode();
            if mode.intersects(TermMode::MOUSE_MODE) {
                let motion_ok = mode.contains(TermMode::MOUSE_MOTION)
                    || (mode.contains(TermMode::MOUSE_DRAG) && self.left_down);
                if motion_ok && moved {
                    let cb = if self.left_down { 0 } else { 3 };
                    self.report_mouse(cb, true, true);
                }
                return;
            }
        }
        // Local selection drag.
        if self.left_down && moved {
            if let Ok(mut g) = self.state.lock() {
                let d = g.term.grid().display_offset() as i32;
                if let Some(sel) = g.term.selection.as_mut() {
                    sel.update(Point::new(Line(row as i32 - d), Column(col)), side);
                }
            }
            self.request_redraw();
        }
    }

    /// The safe hyperlink target under a cell, if any: the OSC-8 URI first, else a plain URL
    /// scanned from the row. Read-only (no `&mut self`) so hover can call it every move; the
    /// scheme gate (§13 — http/https only, never `file:`/`javascript:`) is applied here.
    fn link_uri_at(&self, col: usize, row: usize) -> Option<String> {
        self.link_at(col, row).map(|(uri, _, _)| uri)
    }

    /// The safe link under a cell **and its column span** on that row: `(uri, start, end_incl)`.
    /// An OSC-8 link spans the contiguous run of cells sharing its URI; a plain URL spans the
    /// detected substring. Used both for the target (hover/click) and to underline the link.
    fn link_at(&self, col: usize, row: usize) -> Option<(String, usize, usize)> {
        let Ok(g) = self.state.lock() else {
            return None;
        };
        let d = g.term.grid().display_offset() as i32;
        let line = Line(row as i32 - d);
        let grid = g.term.grid();
        let cols = grid.columns();
        // A resize (e.g. a split shrinking this pane) can leave `mouse_col`/`row` past the new
        // grid before the next `cell_at`; guard the index so a stale hover never panics.
        if col >= cols || row >= grid.screen_lines() {
            return None;
        }
        if let Some(h) = grid[line][Column(col)].hyperlink() {
            let uri = h.uri().to_string();
            if !is_safe_url(&uri) {
                return None;
            }
            // Expand over the run of cells that carry the same OSC-8 URI.
            let same = |c: usize| grid[line][Column(c)].hyperlink().is_some_and(|x| x.uri() == uri);
            let mut start = col;
            while start > 0 && same(start - 1) {
                start -= 1;
            }
            let mut end = col;
            while end + 1 < cols && same(end + 1) {
                end += 1;
            }
            return Some((uri, start, end));
        }
        let text: String = (0..cols).map(|c| grid[line][Column(c)].c).collect();
        url_span_at(&text, col)
    }

    /// Ctrl+click on a hyperlink: instead of opening straight away, raise a **confirm modal**
    /// showing the real target (the visible OSC-8 text can differ from the URI — §13). Returns
    /// true when a link was found (so the click is consumed).
    fn confirm_hyperlink_at(&mut self, col: usize, row: usize) -> bool {
        match self.link_uri_at(col, row) {
            Some(uri) => {
                self.link_confirm = Some(uri);
                self.request_redraw();
                true
            }
            None => false,
        }
    }

    /// Key handling for the link-open confirm modal: Enter/`o`/`y` opens the target via
    /// `xdg-open`, Esc/`n` cancels. Either way the modal closes.
    fn link_confirm_key(&mut self, key: &Key) {
        let open = match key {
            Key::Named(NamedKey::Enter) => true,
            Key::Named(NamedKey::Escape) => false,
            Key::Character(c) if c.eq_ignore_ascii_case("o") || c.eq_ignore_ascii_case("y") => true,
            Key::Character(c) if c.eq_ignore_ascii_case("n") => false,
            _ => return,
        };
        if let Some(uri) = self.link_confirm.take() {
            if open && is_safe_url(&uri) {
                let _ = std::process::Command::new("xdg-open").arg(&uri).spawn();
            }
        }
        self.request_redraw();
    }

    /// Hover affordance: when Ctrl is held over a safe link, show a pointing-hand cursor and
    /// **accent-underline the link** so it reads as clickable and it's clear which link will
    /// open; otherwise the default cursor and no highlight. Cheap — only locks the grid while
    /// Ctrl is down, and only redraws / calls `set_cursor` when the state actually flips.
    fn update_link_hover(&mut self) {
        let link = self
            .modifiers
            .control_key()
            .then(|| self.link_at(self.mouse_col, self.mouse_row))
            .flatten();
        let range = link.map(|(_, s, e)| (self.mouse_row, s, e));
        if range != self.hovered_link {
            self.hovered_link = range;
            self.request_redraw(); // repaint so the accent underline tracks the cursor
        }
        let over = range.is_some();
        if over != self.link_hover {
            self.link_hover = over;
            if let Some(w) = &self.window {
                w.set_cursor(if over { CursorIcon::Pointer } else { CursorIcon::Default });
            }
        }
    }

    fn on_mouse_button(&mut self, button: MouseButton, pressed: bool) {
        let cb_base = match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            _ => return,
        };
        // While the help overlay is open, any click dismisses it (backdrop-to-close).
        if self.help_on && button == MouseButton::Left && pressed {
            self.help_on = false;
            self.request_redraw();
            return;
        }
        // While the du treemap is open, a left-click zooms into the clicked box.
        if self.du_on && button == MouseButton::Left && pressed {
            self.du_click(self.mouse_px as f32, self.mouse_py as f32);
            return;
        }
        // A click in the visual tab bar switches tabs (never reaches the grid).
        if button == MouseButton::Left
            && pressed
            && self.sessions.len() > 1
            && self.mouse_py < TAB_BAR_H as f64
        {
            let w = self
                .window
                .as_ref()
                .map(|win| win.inner_size().width as f32)
                .unwrap_or(1.0);
            match tab_bar_hit(self.mouse_px, w, self.sessions.len()) {
                Some(i) => {
                    self.switch_to(i);
                    self.tab_drag = Some(i); // begin a drag-to-reorder from this tab
                }
                None => self.new_tab(), // the "+" button
            }
            return;
        }
        // Grab a split divider to drag-resize the panes on either side.
        if button == MouseButton::Left && pressed {
            let (w, h) = self
                .window
                .as_ref()
                .map(|win| (win.inner_size().width as f32, win.inner_size().height as f32))
                .unwrap_or((1.0, 1.0));
            if let Some(i) = self.divider_at(self.mouse_px, self.mouse_py, w, h) {
                self.div_drag = Some(i);
                return;
            }
        }
        // Ctrl+click a hyperlink → confirm modal (explicit action, §13), never auto-opens.
        if button == MouseButton::Left && pressed && self.modifiers.control_key() {
            let (col, row) = (self.mouse_col, self.mouse_row);
            if self.confirm_hyperlink_at(col, row) {
                return;
            }
        }
        if button == MouseButton::Left {
            self.left_down = pressed;
            if !pressed {
                self.tab_drag = None; // release ends any tab-reorder drag
                self.div_drag = None; // and any divider-resize drag
            }
        }
        // Report to the app unless Shift forces local handling.
        if !self.modifiers.shift_key() && self.report_mouse(cb_base, pressed, false) {
            return;
        }
        match button {
            MouseButton::Left if pressed => {
                let (col, row) = (self.mouse_col, self.mouse_row);
                // Count rapid clicks on the same cell: 1 = char, 2 = word, 3 = line.
                let now = std::time::Instant::now();
                let (same, elapsed) = match self.last_click {
                    Some((t, c, r)) => (c == col && r == row, now.saturating_duration_since(t).as_millis()),
                    None => (false, u128::MAX),
                };
                self.click_count = next_click_count(self.click_count, same, elapsed);
                self.last_click = Some((now, col, row));
                // Alt-drag starts a block (rectangular / column) selection; Ctrl is taken by
                // link-open, so Alt is the block modifier (matches iTerm2/Konsole/GNOME).
                let ty = selection_type_for_click(self.click_count, self.modifiers.alt_key());
                if let Ok(mut g) = self.state.lock() {
                    let d = g.term.grid().display_offset() as i32;
                    g.term.selection = Some(Selection::new(
                        ty,
                        Point::new(Line(row as i32 - d), Column(col)),
                        Side::Left,
                    ));
                }
                // Word/line selections are complete on press — copy them immediately.
                if self.click_count >= 2 {
                    self.copy_selection();
                }
                self.request_redraw();
            }
            MouseButton::Left => self.copy_selection(), // release: auto-copy
            MouseButton::Middle if pressed => self.paste_primary(), // X11 middle-click paste
            _ => {}
        }
    }

    fn on_mouse_wheel(&mut self, delta: MouseScrollDelta) {
        let up = match delta {
            MouseScrollDelta::LineDelta(_, y) => y > 0.0,
            MouseScrollDelta::PixelDelta(p) => p.y > 0.0,
        };
        // While the preview panel is open it owns the wheel — scroll its (possibly long)
        // output rather than the scrollback (the panel isn't modal, so keys still type).
        if self.preview_on && self.preview_ran {
            self.preview_scroll_by(3, !up);
            return;
        }
        if !self.modifiers.shift_key() && self.report_mouse(if up { 64 } else { 65 }, true, false) {
            return; // app is in mouse mode → wheel goes to it
        }
        self.scroll(if up { Scroll::Delta(3) } else { Scroll::Delta(-3) });
    }

    fn copy_selection(&mut self) {
        let text = self.state.lock().ok().and_then(|g| g.term.selection_to_string());
        if let Some(text) = text {
            if !text.is_empty() {
                if let Some(clip) = self.clipboard.as_mut() {
                    let _ = clip.set_text(text.clone());
                }
                // Also own the X11/Wayland PRIMARY selection so other apps (and our own
                // middle-click) can paste the highlight without an explicit copy — the
                // select-to-copy / middle-click-paste convention.
                self.set_primary(&text);
            }
        }
    }

    /// Publish `text` to the PRIMARY selection (the middle-click paste source), separate from
    /// the CLIPBOARD. Linux-only; a no-op elsewhere. Our `arboard::Clipboard` holds the
    /// selection for as long as the app runs, so other X clients can request it.
    fn set_primary(&mut self, text: &str) {
        #[cfg(target_os = "linux")]
        if let Some(clip) = self.clipboard.as_mut() {
            use arboard::{LinuxClipboardKind, SetExtLinux};
            let _ = clip.set().clipboard(LinuxClipboardKind::Primary).text(text.to_owned());
        }
        #[cfg(not(target_os = "linux"))]
        let _ = text;
    }

    /// Read the CLIPBOARD, keeping the three failure modes apart (see [`ClipRead`]) instead
    /// of flattening them into one `Option`.
    fn read_clipboard(&mut self) -> ClipRead {
        let Some(clip) = self.clipboard.as_mut() else {
            return ClipRead::Unavailable;
        };
        match clip.get_text() {
            Ok(t) if t.is_empty() => ClipRead::Empty,
            Ok(t) => ClipRead::Text(t),
            Err(e) => ClipRead::Failed(e.to_string()),
        }
    }

    /// Read the PRIMARY selection (middle-click paste), falling back to the CLIPBOARD when
    /// PRIMARY is empty or unavailable (e.g. non-Linux, or nothing selected anywhere). The
    /// reported failure is the CLIPBOARD's, since that is the one that had the last word.
    fn read_primary(&mut self) -> ClipRead {
        #[cfg(target_os = "linux")]
        if let Some(clip) = self.clipboard.as_mut() {
            use arboard::{GetExtLinux, LinuxClipboardKind};
            if let Ok(t) = clip.get().clipboard(LinuxClipboardKind::Primary).text() {
                if !t.is_empty() {
                    return ClipRead::Text(t);
                }
            }
        }
        self.read_clipboard()
    }

    /// Paste from the CLIPBOARD (Ctrl+Shift+V).
    fn paste_clipboard(&mut self) {
        let read = self.read_clipboard();
        self.paste_read(read);
    }

    /// Paste from the PRIMARY selection (middle-click) — the X11 select-to-paste convention.
    fn paste_primary(&mut self) {
        let read = self.read_primary();
        self.paste_read(read);
    }

    /// Either paste the text, or say why there was none. Without this the two failure
    /// modes are indistinguishable from a working paste of nothing (PR #158).
    fn paste_read(&mut self, read: ClipRead) {
        match read {
            ClipRead::Text(text) => self.paste_text(text),
            other => {
                if let Some((level, msg)) = clip_read_toast(&other) {
                    self.show_toast(level, msg);
                }
            }
        }
    }

    /// Raise a transient corner message, replacing any live one. Nothing blocks and no key
    /// dismisses it: it expires on its own, and a timer thread nudges the loop awake then
    /// so the final frame (without it) actually gets drawn under `ControlFlow::Wait`.
    fn show_toast(&mut self, level: ToastLevel, text: impl Into<String>) {
        let dwell = level.dwell();
        self.toast = Some(Toast { text: text.into(), level, until: std::time::Instant::now() + dwell });
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            std::thread::sleep(dwell + std::time::Duration::from_millis(30));
            let _ = proxy.send_event(UserEvent::Redraw);
        });
        self.request_redraw();
    }

    /// Common paste path: strip the injection marker, then either send or (for a risky
    /// multi-line paste into a non-bracketed app) raise the confirm modal. Shared by the
    /// clipboard and primary paste sources so both get the §13 guard.
    fn paste_text(&mut self, text: String) {
        // Strip any embedded paste-end marker (§13 paste-injection guard).
        let clean = text.replace("\x1b[201~", "");
        let bracketed = self.term_mode().contains(TermMode::BRACKETED_PASTE);
        if paste_needs_confirm(&clean, bracketed) {
            self.paste_confirm = Some(clean);
            self.request_redraw();
            return;
        }
        self.send_paste(&clean, bracketed);
    }

    /// Write pasted text to the PTY, wrapped in the bracketed-paste markers when the app
    /// enabled them. Shared by the direct paste path and the confirmed multi-line path.
    fn send_paste(&mut self, clean: &str, bracketed: bool) {
        let mut out = Vec::with_capacity(clean.len() + 12);
        if bracketed {
            out.extend_from_slice(b"\x1b[200~");
        }
        out.extend_from_slice(clean.as_bytes());
        if bracketed {
            out.extend_from_slice(b"\x1b[201~");
        }
        self.pty_write(&out);
        self.schedule_preview(); // pasted commands preview too (grid-read after debounce)
    }

    /// Key handling for the multi-line paste confirm modal: Enter/`y` pastes (non-bracketed —
    /// it only opens in that case), Esc/`n` discards it. Either way the modal closes.
    fn paste_confirm_key(&mut self, key: &Key) {
        let paste = match key {
            Key::Named(NamedKey::Enter) => true,
            Key::Named(NamedKey::Escape) => false,
            Key::Character(c) if c.eq_ignore_ascii_case("y") => true,
            Key::Character(c) if c.eq_ignore_ascii_case("n") => false,
            _ => return,
        };
        if let Some(text) = self.paste_confirm.take() {
            if paste {
                self.send_paste(&text, false);
            }
        }
        self.request_redraw();
    }

    /// The pixel rectangle the split layout fills for a `w`×`h` window: the whole grid area below
    /// the tab bar. Panes get sub-rects of this from the layout tree.
    fn grid_region(&self, w: f32, h: f32) -> PaneRect {
        let top = top_offset(self.sessions.len());
        PaneRect { x: 0.0, y: top, w, h: (h - top - PAD).max(1.0) }
    }

    /// Leaf pixel rects for the current layout at `w`×`h`, parallel to `self.layout.leaves()`.
    fn pane_rects(&self, w: f32, h: f32) -> Vec<PaneRect> {
        let mut out = Vec::new();
        layout_rects(&self.layout, self.grid_region(w, h), DIVIDER, &mut out);
        out
    }

    /// Every divider strip for the current layout at `w`×`h`, for drawing and grab hit-testing.
    fn dividers(&self, w: f32, h: f32) -> Vec<DividerInfo> {
        let mut out = Vec::new();
        let mut path = Vec::new();
        layout_dividers(&self.layout, self.grid_region(w, h), DIVIDER, &mut path, &mut out);
        out
    }

    /// The divider (index into [`Self::dividers`]) under a cursor at `(px, py)` when within a few
    /// pixels of its centre-line and inside its span — for starting a drag-to-resize.
    fn divider_at(&self, px: f64, py: f64, w: f32, h: f32) -> Option<usize> {
        const GRAB: f32 = 5.0;
        let (px, py) = (px as f32, py as f32);
        self.dividers(w, h).iter().position(|d| {
            let r = d.rect;
            if d.vertical {
                (px - (r.x + r.w / 2.0)).abs() <= GRAB && py >= r.y && py <= r.y + r.h
            } else {
                (py - (r.y + r.h / 2.0)).abs() <= GRAB && px >= r.x && px <= r.x + r.w
            }
        })
    }

    /// Drag divider `i` to the cursor, editing the ratios of the split node it belongs to and
    /// re-sizing the panes. The boundary is measured within that node's own rect, so a nested
    /// split resizes independently of its ancestors.
    fn drag_divider_to(&mut self, i: usize, px: f64, py: f64, w: f32, h: f32) {
        let divs = self.dividers(w, h);
        let Some(d) = divs.get(i) else { return };
        let (vertical, node, path, idx) = (d.vertical, d.node, d.path.clone(), d.idx);
        if let Layout::Split { ratios, .. } = self.layout.node_at_mut(&path) {
            let n = ratios.len();
            let (start, span, coord) = if vertical { (node.x, node.w, px as f32) } else { (node.y, node.h, py as f32) };
            let usable = (span - (n as f32 - 1.0) * DIVIDER).max(1.0);
            let boundary = ((coord - start - idx as f32 * DIVIDER) / usable).clamp(0.0, 1.0);
            *ratios = adjust_divider(ratios, idx, boundary);
        }
        self.reflow();
    }

    fn resize(&mut self, w: u32, h: u32) {
        let (cell_w, line_h) = self.cell_metrics();
        let top = top_offset(self.sessions.len());
        let cols = (((w as f32 - 2.0 * PAD) / cell_w).floor() as u16).max(1);
        let rows = (((h as f32 - top - PAD) / line_h).floor() as u16).max(1);
        if let Some(gfx) = &mut self.gfx {
            gfx.resize(w, h);
        }
        // Each split pane gets its own cell box, sized by its layout rect; a background (non-pane)
        // tab stays full so switching to it needs no reflow. `dims(rect)` converts a pane's pixel
        // rect to `(cols, rows, w_px, h_px)`; a single-pane layout's one rect is the whole grid.
        let leaves = self.layout.leaves();
        let rects = self.pane_rects(w as f32, h as f32);
        let dims = |rc: &PaneRect| -> (u16, u16, f32, f32) {
            (
                (((rc.w - 2.0 * PAD) / cell_w).floor() as u16).max(1),
                ((rc.h / line_h).floor() as u16).max(1),
                rc.w,
                rc.h,
            )
        };
        for (i, s) in self.sessions.iter().enumerate() {
            let (c, r, cwpx, rhpx) = leaves
                .iter()
                .position(|&p| p == i)
                .and_then(|pi| rects.get(pi))
                .map(dims)
                .unwrap_or((cols, rows, w as f32, h as f32));
            if let Ok(mut g) = s.state.lock() {
                g.term.resize(TermSize::new(c as usize, r as usize));
            }
            if let Ok(p) = s.pty.lock() {
                let _ = p.resize(c, r, cwpx as u16, rhpx as u16);
            }
        }
        // `self.cols`/`rows` track the *focused* pane (mouse mapping, split spawn size).
        let (fc, fr, _, _) = rects.get(self.focus).map(dims).unwrap_or((cols, rows, 0.0, 0.0));
        self.cols = fc;
        self.rows = fr;
    }

    fn request_redraw(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    fn pty_write(&self, data: &[u8]) {
        if let Ok(mut p) = self.pty.lock() {
            let _ = p.write(data);
        }
    }

    /// Window focus changed. When the app enabled **focus reporting** (DECSET 1004,
    /// `TermMode::FOCUS_IN_OUT` — nvim/tmux use it for autoread / pane focus), send the
    /// XTFOCUS report (`CSI I` in, `CSI O` out) to the active session.
    fn on_focus(&mut self, focused: bool) {
        let wants = self
            .state
            .lock()
            .map(|g| g.term.mode().contains(TermMode::FOCUS_IN_OUT))
            .unwrap_or(false);
        if wants {
            self.pty_write(focus_report(focused));
        }
    }

    /// Window title reflects the active tab (with `[i/n]` when there's more than one).
    fn update_title(&self) {
        if let (Some(w), Some(s)) = (&self.window, self.sessions.get(self.active)) {
            let t = if self.sessions.len() > 1 {
                format!("{} [{}/{}]", s.title, self.active + 1, self.sessions.len())
            } else {
                s.title.clone()
            };
            w.set_title(&t);
        }
    }

    /// Make tab `i` active: re-point the active-session Arcs, swap the renderer's image
    /// layer, and repaint.
    fn switch_to(&mut self, i: usize) {
        let Some(s) = self.sessions.get(i) else { return };
        self.active = i;
        self.state = Arc::clone(&s.state);
        self.pty = Arc::clone(&s.pty);
        self.images = Arc::clone(&s.images);
        if let Some(gfx) = &mut self.gfx {
            gfx.r.set_images(Arc::clone(&self.images));
        }
        self.cursor_on = true;
        self.update_title();
        self.request_redraw();
    }

    /// Cycle to the next/previous tab (wrapping); no-op with a single tab.
    fn cycle_tab(&mut self, forward: bool) {
        let n = self.sessions.len();
        if n > 1 {
            let next = if forward { (self.active + 1) % n } else { (self.active + n - 1) % n };
            self.switch_to(next);
            self.collapse_layout();
        }
    }

    /// Collapse any split back to the single active pane. Called by every session op (tab
    /// switch / new / close / reorder), which would otherwise leave stale session indices in the
    /// layout tree.
    fn collapse_layout(&mut self) {
        self.layout = Layout::Leaf(self.active);
        self.focus = 0;
    }

    /// Move tab `from` to position `to` in the tab strip (drag-to-reorder). Only in the classic
    /// single-pane view — reordering the session list under a split would scramble the layout.
    fn reorder_tab(&mut self, from: usize, to: usize) {
        if from == to
            || !self.layout.is_single()
            || from >= self.sessions.len()
            || to >= self.sessions.len()
        {
            return;
        }
        let s = self.sessions.remove(from);
        self.sessions.insert(to, s);
        self.active = move_index(self.active, from, to);
        self.collapse_layout();
        self.update_title(); // the `[i/n]` index may have changed
        self.request_redraw();
    }

    /// Run a bound keyboard action. The single place app shortcuts take effect, so the
    /// keybinding table (defaults + config) fully drives behavior + the help overlay.
    fn dispatch(&mut self, action: Action, event_loop: &ActiveEventLoop) {
        match action {
            Action::NewTab => self.new_tab(),
            Action::CloseTab => {
                if self.close_session(self.active) {
                    event_loop.exit();
                }
            }
            Action::NextTab => self.cycle_tab(true),
            Action::PrevTab => self.cycle_tab(false),
            Action::Copy => self.copy_selection(),
            Action::Paste => self.paste_clipboard(),
            Action::Search => self.search_open(),
            Action::Palette => self.palette_open(),
            Action::ToggleMan => self.man_open(),
            Action::TogglePreview => self.preview_toggle(),
            Action::EnhancePs => {
                // Overloaded on the typed command (spec §2): `cd` → tree picker, `du` →
                // disk-usage treemap, `free` → memory gauge, `df` → disk-free gauge, `ping` →
                // latency chart, `uptime` → load gauge, `netstat`/`ss` → connections table,
                // `git` → status preview, anything else → the ps decorator.
                match first_command_token(&self.grid_command_line()) {
                    "cd" => self.cd_open(),
                    "du" => self.du_open(),
                    "free" => self.free_open(),
                    "df" => self.df_open(),
                    "ping" => self.ping_open(),
                    "uptime" => self.load_open(),
                    "netstat" | "ss" => self.net_open(),
                    "git" => self.git_open(),
                    _ => self.ps_open(),
                }
            }
            Action::EnhancePsInplace => {
                self.ps_inplace = !self.ps_inplace;
                self.request_redraw();
            }
            Action::Ai => self.ai_open(),
            Action::Explain => self.explain_open(),
            Action::AnalyzeWindow => self.analyze_window_open(),
            Action::PreviewUrl => self.preview_url_open(),
            Action::SplitRight => self.split(SplitDir::Vertical),
            Action::SplitDown => self.split(SplitDir::Horizontal),
            Action::FocusPane => self.focus_pane(),
            Action::ZoomIn => self.zoom_by(1.0),
            Action::ZoomOut => self.zoom_by(-1.0),
            Action::ZoomReset => self.zoom_reset(),
            Action::Help => {
                self.help_on = !self.help_on;
                self.request_redraw();
            }
        }
    }

    /// Recompute the grid for the current window size — used when the tab bar
    /// appears/disappears (1↔2 tabs) and the usable height changes.
    fn reflow(&mut self) {
        if let Some(w) = &self.window {
            let sz = w.inner_size();
            self.resize(sz.width, sz.height);
        }
    }

    /// Open a new tab running `$SHELL` at the current grid size, and switch to it.
    fn new_tab(&mut self) {
        let cfg = load_config();
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        match spawn_session(self.next_id, &self.proxy, self.cols, self.rows, &cfg, shell, vec![], None, false) {
            Ok(session) => {
                self.next_id += 1;
                self.sessions.push(session);
                let showed_bar = self.sessions.len() == 2;
                self.switch_to(self.sessions.len() - 1);
                self.collapse_layout();
                if showed_bar {
                    self.reflow(); // bar just appeared → grid lost a row
                }
            }
            Err(e) => eprintln!("new tab: {e}"),
        }
    }

    /// Split the focused pane, tiling as columns (`Vertical`) or rows (`Horizontal`) and focusing
    /// the new shell. Splitting nests: if the focused pane's parent already runs the requested way
    /// the new pane joins it, otherwise the pane is subdivided the other way. A tab op collapses
    /// the whole layout back to one pane.
    fn split(&mut self, dir: SplitDir) {
        let cfg = load_config();
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let cwd = self.session_cwd();
        match spawn_session(self.next_id, &self.proxy, self.cols.max(1), self.rows.max(1), &cfg, shell, vec![], cwd, false) {
            Ok(session) => {
                self.next_id += 1;
                self.sessions.push(session);
                let new_idx = self.sessions.len() - 1;
                // Subdivide the focused leaf; then focus follows the new pane by its traversal order.
                if let Some(path) = self.layout.leaf_path(self.focus) {
                    self.layout.split_leaf(&path, dir, new_idx);
                }
                self.focus = self.layout.leaves().iter().position(|&s| s == new_idx).unwrap_or(self.focus);
                self.switch_to(new_idx); // mirrors state/pty/images; leaves the layout intact
                self.reflow();           // re-size every pane to its rect
            }
            Err(e) => eprintln!("split: {e}"),
        }
    }

    /// Cycle focus to the next split pane in traversal order (wrapping).
    fn focus_pane(&mut self) {
        let n = self.layout.leaf_count();
        if n < 2 {
            return;
        }
        self.focus = (self.focus + 1) % n;
        if let Some(&si) = self.layout.leaves().get(self.focus) {
            self.switch_to(si); // updates `active`; keeps the layout/focus
        }
    }

    /// Close tab `idx` (reaps its shell). Returns true when no tabs remain.
    fn close_session(&mut self, idx: usize) -> bool {
        if idx >= self.sessions.len() {
            return self.sessions.is_empty();
        }
        if let Ok(mut p) = self.sessions[idx].pty.lock() {
            let _ = p.kill();
        }
        self.sessions.remove(idx);
        if self.sessions.is_empty() {
            return true;
        }
        let hid_bar = self.sessions.len() == 1;
        self.switch_to(active_after_close(self.active, idx, self.sessions.len()));
        self.collapse_layout(); // any split collapses (keeps session indices valid)
        if hid_bar {
            self.reflow(); // bar just disappeared → grid regained a row
        }
        false
    }

    /// Open the incremental-search overlay (reusing any previous query).
    fn search_open(&mut self) {
        self.search_on = true;
        self.search_recompute();
    }

    /// Close the overlay and drop the highlights (the query is kept for reopen).
    fn search_close(&mut self) {
        self.search_on = false;
        self.request_redraw();
    }

    /// Handle a key while the overlay owns input: Esc closes, Enter/↓ next match,
    /// Shift+Enter/↑ previous, Backspace edits, printable text extends the query.
    fn search_key(&mut self, key: &Key, text: Option<&str>, shift: bool) {
        match key {
            Key::Named(NamedKey::Escape) => self.search_close(),
            Key::Named(NamedKey::Enter) => self.search_step(!shift), // Shift+Enter = previous
            Key::Named(NamedKey::ArrowDown) => self.search_step(true),
            Key::Named(NamedKey::ArrowUp) => self.search_step(false),
            Key::Named(NamedKey::Backspace) if !self.search_query.is_empty() => {
                self.search_query.pop();
                self.search_recompute();
            }
            _ => {
                if let Some(t) = text {
                    let add: String = t.chars().filter(|c| !c.is_control()).collect();
                    if !add.is_empty() {
                        self.search_query.push_str(&add);
                        self.search_recompute();
                    }
                }
            }
        }
    }

    /// Recompute all matches for the current query across the whole buffer (scrollback
    /// included), pick the one nearest the current view, and scroll it in.
    fn search_recompute(&mut self) {
        self.search_matches.clear();
        self.search_idx = 0;
        let q = self.search_query.clone();
        if !q.is_empty() {
            if let Ok(g) = self.state.lock() {
                self.search_matches = find_matches(&g.term, &q, SEARCH_MAX_MATCHES);
            }
        }
        // Pick the first match at or below the current viewport top, else the last.
        if !self.search_matches.is_empty() {
            let view_top = self
                .state
                .lock()
                .ok()
                .map(|g| -(g.term.grid().display_offset() as i32))
                .unwrap_or(0);
            let starts: Vec<i32> = self.search_matches.iter().map(|m| m.start().line.0).collect();
            self.search_idx = nearest_match_index(&starts, view_top);
            self.search_scroll_to_current();
        }
        self.request_redraw();
    }

    /// Advance to the next/previous match (wrapping) and scroll it into view.
    fn search_step(&mut self, forward: bool) {
        let n = self.search_matches.len();
        if n == 0 {
            return;
        }
        self.search_idx = search_step_index(self.search_idx, n, forward);
        self.search_scroll_to_current();
        self.request_redraw();
    }

    /// Scroll the display so the current match's start line is on screen.
    fn search_scroll_to_current(&mut self) {
        if let Some(m) = self.search_matches.get(self.search_idx).cloned() {
            if let Ok(mut g) = self.state.lock() {
                g.term.scroll_to_point(*m.start());
            }
        }
    }

    /// Paint search highlights onto a freshly built snapshot: every visible match gets
    /// a highlight bg, the current one a brighter bg + dark fg. No-op when closed.
    /// Decorate `ps aux` output **in place** in the visible scrollback (spec §6 in-place
    /// render): every visible line that parses as an aux data row is heat-coloured on
    /// `%CPU`/`%MEM`, has its exact-zero measurements elided to a muted `–`, its dropped
    /// `VSZ` column dimmed, and — for kernel threads — the whole line dimmed so the noise
    /// recedes. Purely a per-frame colour/char transform on the snapshot: it scrolls with
    /// the buffer, needs no block tracking, and never touches the real grid (copy/paste of
    /// the output stays byte-identical). Rows aren't folded away — the grid has fixed
    /// physical lines, so folding would corrupt scrollback; dimming is the in-place stand-in.
    fn apply_ps_inplace(&self, snap: &mut Snapshot) {
        if !self.ps_inplace {
            return;
        }
        let cols = snap.cols;
        let muted = blend(self.theme.bg, self.theme.fg, 0.55);
        let dim = blend(self.theme.bg, self.theme.fg, 0.32);
        let no_color = std::env::var_os("NO_COLOR").is_some();
        for r in 0..snap.rows {
            let line: String = (0..cols).map(|c| snap.cell(r, c).c).collect();
            let repaired = repair_truncated_kernel(line.trim_end());
            let Some(row) = sampa_ps_decorate::parse_aux_row(&repaired) else {
                continue;
            };
            let base = r * cols;
            if row.is_kernel {
                for c in 0..cols {
                    snap.cells[base + c].fg = dim;
                }
                continue;
            }
            let spans = field_spans(&line, 6); // USER PID %CPU %MEM VSZ RSS
            if spans.len() < 6 {
                continue;
            }
            // Heat-colour %CPU (field 2) / %MEM (field 3); elide an exact zero to a muted "–".
            for (fi, val) in [(2usize, row.cpu), (3usize, row.mem)] {
                let (s, e) = spans[fi];
                if val == 0.0 {
                    for c in s..e.min(cols) {
                        snap.cells[base + c].c = ' ';
                        snap.cells[base + c].fg = muted;
                    }
                    if e >= 1 && e - 1 < cols {
                        snap.cells[base + e - 1].c = '–';
                    }
                } else {
                    let col = heat_band(val, false, no_color, self.theme.fg, muted);
                    for c in s..e.min(cols) {
                        snap.cells[base + c].fg = col;
                    }
                }
            }
            // Dim VSZ (field 4) — the column the quiet view drops.
            let (vs, ve) = spans[4];
            for c in vs..ve.min(cols) {
                snap.cells[base + c].fg = dim;
            }
        }
    }

    fn apply_search_highlight(&self, snap: &mut Snapshot) {
        if !self.search_on || self.search_matches.is_empty() {
            return;
        }
        let (rows, cols, offset) = (snap.rows, snap.cols, snap.offset);
        for (i, m) in self.search_matches.iter().enumerate() {
            let current = i == self.search_idx;
            let (s, e) = (m.start(), m.end());
            for abs in s.line.0..=e.line.0 {
                let r = abs + offset;
                if r < 0 || r as usize >= rows {
                    continue;
                }
                let c0 = if abs == s.line.0 { s.column.0 } else { 0 };
                let c1 = if abs == e.line.0 { e.column.0 } else { cols - 1 };
                for c in c0..=c1.min(cols - 1) {
                    let cell = &mut snap.cells[r as usize * cols + c];
                    if current {
                        cell.bg = SEARCH_CURRENT_BG;
                        cell.fg = [0x14, 0x14, 0x14];
                    } else {
                        cell.bg = SEARCH_MATCH_BG;
                    }
                }
            }
        }
    }

    /// The one-line search-bar text: the query plus a match counter (or "no matches").
    fn search_bar_text(&self) -> String {
        format_search_bar(&self.search_query, self.search_matches.len(), self.search_idx)
    }

    /// Open the command palette: enumerate `$PATH` executables once, reset the query.
    fn palette_open(&mut self) {
        let path = std::env::var("PATH").unwrap_or_default();
        self.palette_all = list_executables(&path);
        self.palette_query.clear();
        self.palette_on = true;
        self.palette_refilter();
    }

    fn palette_close(&mut self) {
        self.palette_on = false;
        self.request_redraw();
    }

    /// Keys while the palette owns input: Esc closes, Enter inserts the selected command at the
    /// prompt (Shift+Enter runs it immediately), ↑/↓ move the selection, Backspace/text edit the
    /// query.
    fn palette_key(&mut self, key: &Key, text: Option<&str>, shift: bool) {
        match key {
            Key::Named(NamedKey::Escape) => self.palette_close(),
            Key::Named(NamedKey::Enter) => self.palette_run(shift),
            Key::Named(NamedKey::ArrowDown) => self.palette_move(true),
            Key::Named(NamedKey::ArrowUp) => self.palette_move(false),
            Key::Named(NamedKey::Backspace) if !self.palette_query.is_empty() => {
                self.palette_query.pop();
                self.palette_refilter();
            }
            _ => {
                if let Some(t) = text {
                    let add: String = t.chars().filter(|c| !c.is_control()).collect();
                    if !add.is_empty() {
                        self.palette_query.push_str(&add);
                        self.palette_refilter();
                    }
                }
            }
        }
    }

    /// Re-run the fuzzy filter for the current query and reset the selection to the top.
    /// Frecency (recency-weighted use count) orders an empty query and breaks fuzzy-score ties.
    fn palette_refilter(&mut self) {
        let now = now_unix();
        let frec = &self.palette_frecency;
        self.palette_filtered =
            filter_commands(&self.palette_all, &self.palette_query, PALETTE_MAX, |c| frec.score(c, now));
        self.palette_idx = 0;
        self.request_redraw();
    }

    /// Move the selection down/up, clamped (no wrap).
    fn palette_move(&mut self, down: bool) {
        let n = self.palette_filtered.len();
        if n == 0 {
            return;
        }
        self.palette_idx = if down {
            (self.palette_idx + 1).min(n - 1)
        } else {
            self.palette_idx.saturating_sub(1)
        };
        self.request_redraw();
    }

    /// Put the selected command at the prompt, then close. **Enter** inserts `"<cmd> "` and
    /// stops so the user can add args; **`run`** (Shift+Enter) appends a newline to execute it
    /// straight away. Either way the pick is recorded for frecency.
    fn palette_run(&mut self, run: bool) {
        if let Some(m) = self.palette_filtered.get(self.palette_idx) {
            let name = m.name.clone();
            let tail = if run { "\n" } else { " " };
            self.pty_write(format!("{name}{tail}").as_bytes());
            self.scroll(Scroll::Bottom);
            // Record the pick so it ranks higher next time, and persist it.
            self.palette_frecency.bump(&name, now_unix());
            if let Some(p) = PaletteFrecency::path() {
                self.palette_frecency.save(&p);
            }
        }
        self.palette_close();
    }

    // --- AI command suggester (opt-in; Sampa's only network surface) -------------
    // spec-ai-overlay.md. Opening the overlay sends nothing; a request is made only
    // when the user types a prompt and presses Enter, and only when `[ai] enabled`.

    /// Open the overlay in the editing state. No network call happens here.
    fn ai_open(&mut self) {
        self.ai_on = true;
        self.ai_query.clear();
        self.ai_state = AiState::Editing;
        self.request_redraw();
    }

    /// Close the overlay and invalidate any in-flight reply (gen bump).
    fn ai_close(&mut self) {
        self.ai_on = false;
        self.ai_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.request_redraw();
    }

    /// Keys while the overlay owns input. Enter's meaning is state-dependent: submit
    /// (Editing/Error), insert-at-prompt (Result), ignored (Pending). Esc closes.
    fn ai_key(&mut self, key: &Key, text: Option<&str>) {
        let editable = matches!(self.ai_state, AiState::Editing | AiState::Error(_));
        match key {
            Key::Named(NamedKey::Escape) => self.ai_close(),
            Key::Named(NamedKey::Enter) => match &self.ai_state {
                // Insert the suggestion at the prompt (trailing space, never a newline —
                // the user reviews/edits and runs it). Same rule as the palette.
                AiState::Result { command, .. } => {
                    let bytes = format!("{command} ").into_bytes();
                    self.pty_write(&bytes);
                    self.scroll(Scroll::Bottom);
                    self.ai_close();
                }
                AiState::Explanation { .. } | AiState::UrlPreview { .. } => self.ai_close(), // read-only
                AiState::Pending => {} // in flight — ignore
                _ => self.ai_submit(),
            },
            Key::Named(NamedKey::Backspace) if editable && !self.ai_query.is_empty() => {
                self.ai_query.pop();
                self.request_redraw();
            }
            _ => {
                // 'c' copies: the suggested command (Result) or the explanation (Explanation).
                let copy = match &self.ai_state {
                    AiState::Result { command, .. } => Some(command.clone()),
                    AiState::Explanation { text, .. } | AiState::UrlPreview { text, .. } => {
                        Some(text.clone())
                    }
                    _ => None,
                };
                if text == Some("c") {
                    if let Some(t) = copy {
                        if let Some(clip) = self.clipboard.as_mut() {
                            let _ = clip.set_text(t);
                        }
                        return;
                    }
                }
                if editable {
                    if let Some(t) = text {
                        let add: String = t.chars().filter(|c| !c.is_control()).collect();
                        if !add.is_empty() {
                            self.ai_query.push_str(&add);
                            self.ai_state = AiState::Editing; // typing clears a prior error
                            self.request_redraw();
                        }
                    }
                }
            }
        }
    }

    /// Gate on `[ai] enabled` + the env key, then fire the blocking `ureq` POST on a
    /// background thread (never the winit thread), posting `AiReady` back via the proxy.
    fn ai_submit(&mut self) {
        let prompt = self.ai_query.trim().to_string();
        if prompt.is_empty() {
            return;
        }
        let cfg = load_config();
        if !cfg.ai.enabled {
            self.ai_state =
                AiState::Error("AI suggester is off — set [ai] enabled = true in config.toml.".into());
            self.request_redraw();
            return;
        }
        let api_key = match std::env::var("ANTHROPIC_API_KEY") {
            Ok(k) if !k.is_empty() => k,
            _ => {
                self.ai_state = AiState::Error(
                    "Set ANTHROPIC_API_KEY in your shell and relaunch Sampa.".into(),
                );
                self.request_redraw();
                return;
            }
        };
        // Least-data default (spec §4): the typed prompt only, unless send_context is on.
        let context = cfg.ai.send_context.then(|| self.ai_context());
        let shell = std::env::var("SHELL")
            .ok()
            .and_then(|s| s.rsplit('/').next().map(str::to_string))
            .unwrap_or_else(|| "sh".into());
        let gen = self.ai_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.ai_state = AiState::Pending;
        self.request_redraw();
        let proxy = self.proxy.clone();
        let params = sampa_ai::Params {
            model: cfg.ai.model,
            endpoint: cfg.ai.endpoint,
            api_key,
            max_tokens: 2048, // headroom for thinking-on models (feasibility §2)
        };
        std::thread::spawn(move || {
            let req = sampa_ai::Request {
                prompt: &prompt,
                context: context.as_deref(),
                os: std::env::consts::OS,
                shell: &shell,
            };
            let result = sampa_ai::suggest_over_network(&params, &req).map_err(|e| e.to_string());
            let _ = proxy.send_event(UserEvent::AiReady { gen, result });
        });
    }

    /// Terminal context for `send_context` (opt-in only): the last visible lines of the
    /// grid, capped. This is the data that would leave the machine — keep it bounded.
    fn ai_context(&self) -> String {
        let Ok(g) = self.state.lock() else {
            return String::new();
        };
        let snap = build_snapshot(&g.term, &self.theme, cursor_style_of(&g.term), false);
        drop(g);
        let text = snap.to_text();
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        let start = lines.len().saturating_sub(40);
        lines[start..].join("\n")
    }

    /// Deliver a background reply, unless it's stale (gen bumped) or the overlay closed.
    fn ai_ready(&mut self, gen: u64, result: Result<sampa_ai::Suggestion, String>) {
        if !self.ai_on || gen != self.ai_gen.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.ai_state = match result {
            Ok(s) => AiState::Result { command: s.command, explanation: s.explanation },
            Err(e) => AiState::Error(e),
        };
        self.request_redraw();
    }

    /// Explain the current command line via the AI overlay (spec-ai-explain §7): reads the
    /// typed command, asks the model to describe it, and shows the answer in the AI card.
    /// Read-only — the command is only *described*, never inserted or run.
    fn explain_open(&mut self) {
        // Reuse the AI card; open it and report gating errors there.
        self.ai_on = true;
        self.man_on = false;
        self.preview_on = false;
        self.ps_on = false;
        self.cd_on = false;

        let command = self.grid_command_line().trim().to_string();
        if command.is_empty() {
            self.ai_state = AiState::Error("Type a command, then press the key to explain it.".into());
            self.request_redraw();
            return;
        }
        let cfg = load_config();
        if !cfg.ai.enabled {
            self.ai_state =
                AiState::Error("AI is off — set [ai] enabled = true in config.toml.".into());
            self.request_redraw();
            return;
        }
        let api_key = match std::env::var("ANTHROPIC_API_KEY") {
            Ok(k) if !k.is_empty() => k,
            _ => {
                self.ai_state =
                    AiState::Error("Set ANTHROPIC_API_KEY in your shell and relaunch Sampa.".into());
                self.request_redraw();
                return;
            }
        };
        let shell = std::env::var("SHELL")
            .ok()
            .and_then(|s| s.rsplit('/').next().map(str::to_string))
            .unwrap_or_else(|| "sh".into());
        let gen = self.ai_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.ai_query = command.clone();
        self.ai_state = AiState::Pending;
        self.request_redraw();
        let proxy = self.proxy.clone();
        let params = sampa_ai::Params {
            model: cfg.ai.model,
            endpoint: cfg.ai.endpoint,
            api_key,
            max_tokens: 2048,
        };
        std::thread::spawn(move || {
            let req = sampa_ai::ExplainRequest { command: &command, os: std::env::consts::OS, shell: &shell };
            let result = sampa_ai::explain_over_network(&params, &req).map_err(|e| e.to_string());
            let _ = proxy.send_event(UserEvent::AiExplainReady { gen, command, result });
        });
    }

    /// Deliver a background explanation, unless it's stale (gen bumped) or the overlay closed.
    fn ai_explain_ready(&mut self, gen: u64, command: String, result: Result<String, String>) {
        if !self.ai_on || gen != self.ai_gen.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.ai_state = match result {
            Ok(text) => AiState::Explanation { command, text },
            Err(e) => AiState::Error(e),
        };
        self.request_redraw();
    }

    /// URL link-preview (spec-url-preview): unfurl the first http(s) URL on the line via the
    /// guarded fetcher and show the card in the AI overlay (read-only). Opt-in — inert unless
    /// `[url_preview] enabled = true`. Egress happens only on this keypress; nothing is run.
    fn preview_url_open(&mut self) {
        self.ai_on = true;
        self.man_on = false;
        self.preview_on = false;
        self.ps_on = false;
        self.cd_on = false;

        let url = match detect_url(&self.grid_command_line()) {
            Some(u) => u,
            None => {
                self.ai_state = AiState::Error("No http(s) URL on the line to preview.".into());
                self.request_redraw();
                return;
            }
        };
        let cfg = load_config().url_preview;
        if !cfg.enabled {
            self.ai_state = AiState::Error(
                "URL preview is off — set [url_preview] enabled = true in config.toml.".into(),
            );
            self.request_redraw();
            return;
        }
        let gen = self.ai_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.ai_query = url.clone();
        self.ai_state = AiState::Pending;
        self.request_redraw();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let fetcher = GuardedFetch {
                max_bytes: cfg.max_bytes,
                timeout: std::time::Duration::from_millis(cfg.timeout_ms),
                max_redirects: cfg.max_redirects,
            };
            let result = fetch_preview(&fetcher, &url).map(|p| (p.url.clone(), format_preview(&p)));
            let _ = proxy.send_event(UserEvent::UrlPreviewReady { gen, result });
        });
    }

    /// Deliver a background URL preview, unless it's stale (gen bumped) or the overlay closed.
    fn url_preview_ready(&mut self, gen: u64, result: Result<(String, String), String>) {
        if !self.ai_on || gen != self.ai_gen.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.ai_state = match result {
            Ok((url, text)) => AiState::UrlPreview { url, text },
            Err(e) => AiState::Error(e),
        };
        self.request_redraw();
    }

    /// Screenshot-analysis (spec-window-analysis): capture the app's own window and ask the
    /// model to review it. Gates like the other AI paths (opt-in + key). Because capturing
    /// needs the GPU (which lives in the render path), this only *arms* the request — the
    /// next `render_now` grabs the frame to a PNG and spawns the call. Reuses the AI card:
    /// Pending → Explanation (read-only). A screenshot is a heavy egress (whatever is on
    /// screen leaves), so pressing the shortcut is the deliberate, consented send.
    fn analyze_window_open(&mut self) {
        self.ai_on = true;
        self.man_on = false;
        self.preview_on = false;
        self.ps_on = false;
        self.cd_on = false;
        self.du_on = false;
        let cfg = load_config();
        if !cfg.ai.enabled {
            self.ai_state =
                AiState::Error("AI is off — set [ai] enabled = true in config.toml.".into());
            self.request_redraw();
            return;
        }
        let api_key = match std::env::var("ANTHROPIC_API_KEY") {
            Ok(k) if !k.is_empty() => k,
            _ => {
                self.ai_state =
                    AiState::Error("Set ANTHROPIC_API_KEY in your shell and relaunch Sampa.".into());
                self.request_redraw();
                return;
            }
        };
        let gen = self.ai_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.ai_query = "screenshot".into();
        self.ai_state = AiState::Pending;
        self.pending_analyze = Some(PendingAnalyze {
            gen,
            params: sampa_ai::Params {
                model: cfg.ai.model,
                endpoint: cfg.ai.endpoint,
                api_key,
                max_tokens: 2048,
            },
        });
        self.request_redraw(); // the next frame performs the capture (see render_now)
    }

    /// Send a captured PNG to the model on a background thread (called from `render_now`
    /// once the frame is grabbed). The image is a heavy egress; the key came from the env.
    fn spawn_analyze(&self, pa: PendingAnalyze, png: Vec<u8>) {
        use base64::Engine;
        let image_base64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let proxy = self.proxy.clone();
        let PendingAnalyze { gen, params } = pa;
        std::thread::spawn(move || {
            let req = sampa_ai::AnalyzeRequest {
                image_base64: &image_base64,
                media_type: "image/png",
                prompt: "This is a screenshot of the Sampa terminal emulator's own UI. \
Analyze it and list the visual/UX issues you find, each with a specific fix.",
            };
            let result = sampa_ai::analyze_over_network(&params, &req).map_err(|e| e.to_string());
            let _ = proxy.send_event(UserEvent::AiAnalyzeReady { gen, result });
        });
    }

    /// Deliver a background screenshot analysis, unless stale or the overlay closed.
    fn ai_analyze_ready(&mut self, gen: u64, result: Result<String, String>) {
        if !self.ai_on || gen != self.ai_gen.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.ai_state = match result {
            Ok(text) => AiState::Explanation { command: "screenshot".into(), text },
            Err(e) => AiState::Error(e),
        };
        self.request_redraw();
    }

    /// Open the man panel for the first token of the current command line, rendering
    /// `man <cmd>` on a background thread (it spawns a process and can block).
    fn man_open(&mut self) {
        let line = self.grid_command_line();
        let cmd = first_command_token(&line).to_string();
        self.man_on = true;
        self.man_scroll = 0;
        self.man_query.clear();
        self.man_searching = false;
        self.man_cmd = cmd.clone();
        if cmd.is_empty() {
            self.man_loading = false;
            self.man_lines = vec!["Type a command, then press Ctrl+Shift+M for its man page.".into()];
        } else if cmd == "gh" {
            // `gh` has no useful man page — show a grouped cheat-sheet of its subcommands
            // (spec-gh-cheatsheet.md), routed through the man panel. Drill in by the typed
            // subcommand path: `gh repo` shows `gh repo`'s commands, a leaf shows raw help.
            let subs = gh_subcommands(&line);
            let display = if subs.is_empty() {
                "gh".to_string()
            } else {
                format!("gh {}", subs.join(" "))
            };
            self.man_cmd = display.clone();
            self.man_loading = true;
            self.man_lines.clear();
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let mut command = std::process::Command::new("gh");
                command.args(&subs).arg("--help");
                let lines = match command.output() {
                    Ok(o) => {
                        // `gh … --help` prints to stdout; fold in stderr just in case.
                        let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
                        text.push_str(&String::from_utf8_lossy(&o.stderr));
                        match parse_gh_help(&text) {
                            // Lead with the command's own description (what it does), then the
                            // grouped subcommands (spec-gh-cheatsheet.md §4).
                            Some(cmds) => {
                                let mut lines = Vec::new();
                                if let Some(desc) = parse_gh_description(&text) {
                                    lines.extend(desc.lines().map(str::to_string));
                                    lines.push(String::new());
                                }
                                lines.extend(gh_cheatsheet_lines(&cmds));
                                lines
                            }
                            // A leaf (no `… COMMANDS` sections) → show its raw help text.
                            None if !text.trim().is_empty() => text.lines().map(str::to_string).collect(),
                            None => vec!["No gh help available.".to_string()],
                        }
                    }
                    Err(_) => vec!["gh not found on PATH.".to_string()],
                };
                let _ = proxy.send_event(UserEvent::ManReady { cmd: display, lines: Some(lines) });
            });
        } else if cmd == "cargo" {
            // `cargo` has a dense `man cargo` — show its subcommand list instead
            // (spec-cargo-cheatsheet.md), like `gh`. Drill in by the typed subcommand path; a
            // leaf (`cargo build`, no `Commands:` section) shows its own raw help.
            let subs = subcommand_path(&line, "cargo");
            let display = if subs.is_empty() {
                "cargo".to_string()
            } else {
                format!("cargo {}", subs.join(" "))
            };
            self.man_cmd = display.clone();
            self.man_loading = true;
            self.man_lines.clear();
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let mut command = std::process::Command::new("cargo");
                command.args(&subs).arg("--help").env("LC_ALL", "C");
                let lines = match command.output() {
                    Ok(o) => {
                        // `cargo … --help` prints to stdout; fold in stderr just in case.
                        let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
                        text.push_str(&String::from_utf8_lossy(&o.stderr));
                        match parse_cargo_help(&text) {
                            Some(cmds) => cargo_cheatsheet_lines(&cmds),
                            // A leaf (no `Commands:` section) → show its raw help text.
                            None if !text.trim().is_empty() => text.lines().map(str::to_string).collect(),
                            None => vec!["No cargo help available.".to_string()],
                        }
                    }
                    Err(_) => vec!["cargo not found on PATH.".to_string()],
                };
                let _ = proxy.send_event(UserEvent::ManReady { cmd: display, lines: Some(lines) });
            });
        } else if cmd == "npm" {
            // `npm` has a paged `--help` — show its command list instead
            // (spec-npm-cheatsheet.md), like `gh`/`cargo`. Drill in by the typed subcommand
            // path; a leaf (`npm install`, no `All commands:` list) shows its own raw help.
            let subs = subcommand_path(&line, "npm");
            let display = if subs.is_empty() {
                "npm".to_string()
            } else {
                format!("npm {}", subs.join(" "))
            };
            self.man_cmd = display.clone();
            self.man_loading = true;
            self.man_lines.clear();
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let mut command = std::process::Command::new("npm");
                command.args(&subs).arg("--help");
                let lines = match command.output() {
                    Ok(o) => {
                        // `npm … --help` prints to stdout; fold in stderr just in case.
                        let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
                        text.push_str(&String::from_utf8_lossy(&o.stderr));
                        match parse_npm_help(&text) {
                            Some(names) => npm_cheatsheet_lines(&names),
                            // A leaf (no `All commands:` list) → show its raw help text.
                            None if !text.trim().is_empty() => text.lines().map(str::to_string).collect(),
                            None => vec!["No npm help available.".to_string()],
                        }
                    }
                    Err(_) => vec!["npm not found on PATH.".to_string()],
                };
                let _ = proxy.send_event(UserEvent::ManReady { cmd: display, lines: Some(lines) });
            });
        } else if cmd == "docker" {
            // `docker` has a long, grouped `--help` — show its command list instead
            // (spec-docker-cheatsheet.md), like `gh`. Drill in by the typed subcommand path
            // (`docker container` → its Commands:); a leaf (`docker run`, no `… Commands:`
            // section) shows its own raw help.
            let subs = subcommand_path(&line, "docker");
            let display = if subs.is_empty() {
                "docker".to_string()
            } else {
                format!("docker {}", subs.join(" "))
            };
            self.man_cmd = display.clone();
            self.man_loading = true;
            self.man_lines.clear();
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let mut command = std::process::Command::new("docker");
                command.args(&subs).arg("--help");
                let lines = match command.output() {
                    Ok(o) => {
                        // `docker … --help` prints to stdout; fold in stderr just in case.
                        let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
                        text.push_str(&String::from_utf8_lossy(&o.stderr));
                        match parse_docker_help(&text) {
                            Some(cmds) => docker_cheatsheet_lines(&cmds),
                            // A leaf (no `… Commands:` sections) → show its raw help text.
                            None if !text.trim().is_empty() => text.lines().map(str::to_string).collect(),
                            None => vec!["No docker help available.".to_string()],
                        }
                    }
                    Err(_) => vec!["docker not found on PATH.".to_string()],
                };
                let _ = proxy.send_event(UserEvent::ManReady { cmd: display, lines: Some(lines) });
            });
        } else if cmd == "kubectl" {
            // `kubectl` has a long, grouped `--help` — show its command list instead
            // (spec-kubectl-cheatsheet.md), like `docker`. Drill in by the typed subcommand path
            // (`kubectl config` → its Available Commands:); a leaf (`kubectl get`, no command
            // section) shows its own raw help.
            let subs = subcommand_path(&line, "kubectl");
            let display = if subs.is_empty() {
                "kubectl".to_string()
            } else {
                format!("kubectl {}", subs.join(" "))
            };
            self.man_cmd = display.clone();
            self.man_loading = true;
            self.man_lines.clear();
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let mut command = std::process::Command::new("kubectl");
                command.args(&subs).arg("--help");
                let lines = match command.output() {
                    Ok(o) => {
                        // `kubectl … --help` prints to stdout; fold in stderr just in case.
                        let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
                        text.push_str(&String::from_utf8_lossy(&o.stderr));
                        match parse_kubectl_help(&text) {
                            Some(cmds) => kubectl_cheatsheet_lines(&cmds),
                            // A leaf (no command section) → show its raw help text.
                            None if !text.trim().is_empty() => text.lines().map(str::to_string).collect(),
                            None => vec!["No kubectl help available.".to_string()],
                        }
                    }
                    Err(_) => vec!["kubectl not found on PATH.".to_string()],
                };
                let _ = proxy.send_event(UserEvent::ManReady { cmd: display, lines: Some(lines) });
            });
        } else if cmd == "helm" {
            // `helm` is a cobra CLI — show its `Available Commands:` list instead
            // (spec-helm-cheatsheet.md), like `kubectl`. Drill in by the typed subcommand path
            // (`helm repo` → its Available Commands:); a leaf (`helm install`, no command
            // section) shows its own raw help.
            let subs = subcommand_path(&line, "helm");
            let display = if subs.is_empty() {
                "helm".to_string()
            } else {
                format!("helm {}", subs.join(" "))
            };
            self.man_cmd = display.clone();
            self.man_loading = true;
            self.man_lines.clear();
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let mut command = std::process::Command::new("helm");
                command.args(&subs).arg("--help");
                let lines = match command.output() {
                    Ok(o) => {
                        // `helm … --help` prints to stdout; fold in stderr just in case.
                        let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
                        text.push_str(&String::from_utf8_lossy(&o.stderr));
                        match parse_helm_help(&text) {
                            Some(cmds) => helm_cheatsheet_lines(&cmds),
                            // A leaf (no command section) → show its raw help text.
                            None if !text.trim().is_empty() => text.lines().map(str::to_string).collect(),
                            None => vec!["No helm help available.".to_string()],
                        }
                    }
                    Err(_) => vec!["helm not found on PATH.".to_string()],
                };
                let _ = proxy.send_event(UserEvent::ManReady { cmd: display, lines: Some(lines) });
            });
        } else if cmd == "aws" {
            // `aws` has a long, groff man-page help — show its service/command list instead
            // (spec-aws-cheatsheet.md). aws uses a `help` pseudo-subcommand (not `--help`), and
            // its output carries ANSI/overstrike, so strip it. Drill in by the typed path
            // (`aws s3` → its AVAILABLE COMMANDS); a leaf (`aws s3 ls`, no AVAILABLE list) shows
            // its own raw (stripped) help.
            let subs = subcommand_path(&line, "aws");
            let display = if subs.is_empty() {
                "aws".to_string()
            } else {
                format!("aws {}", subs.join(" "))
            };
            self.man_cmd = display.clone();
            self.man_loading = true;
            self.man_lines.clear();
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let mut command = std::process::Command::new("aws");
                command
                    .args(&subs)
                    .arg("help")
                    .env("AWS_PAGER", "")
                    .env("PAGER", "cat")
                    .env("MANPAGER", "cat")
                    .env("LC_ALL", "C");
                let lines = match command.output() {
                    Ok(o) => {
                        let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
                        text.push_str(&String::from_utf8_lossy(&o.stderr));
                        match parse_aws_help(&text) {
                            Some(names) => aws_cheatsheet_lines(&names),
                            // A leaf (no AVAILABLE list) → its own help, man-page decoration stripped.
                            None => {
                                let clean = aws_strip(&text);
                                if clean.trim().is_empty() {
                                    vec!["No aws help available.".to_string()]
                                } else {
                                    clean.lines().map(str::to_string).collect()
                                }
                            }
                        }
                    }
                    Err(_) => vec!["aws not found on PATH.".to_string()],
                };
                let _ = proxy.send_event(UserEvent::ManReady { cmd: display, lines: Some(lines) });
            });
        } else {
            self.man_loading = true;
            self.man_lines.clear();
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let lines = sampa_man::render(&cmd)
                    .ok()
                    .flatten()
                    .map(|t| t.lines().map(str::to_string).collect());
                let _ = proxy.send_event(UserEvent::ManReady { cmd, lines });
            });
        }
        self.request_redraw();
    }

    fn man_close(&mut self) {
        self.man_on = false;
        self.request_redraw();
    }

    /// Fill the panel when a background `man` render completes (ignored if the panel was
    /// closed or a newer command was requested in the meantime).
    fn man_ready(&mut self, cmd: String, lines: Option<Vec<String>>) {
        if !self.man_on || cmd != self.man_cmd {
            return;
        }
        self.man_loading = false;
        self.man_scroll = 0;
        self.man_lines =
            lines.unwrap_or_else(|| vec![format!("No man page for '{cmd}'.")]);
        self.request_redraw();
    }

    /// Keys while the man panel owns input. Two modes: normal scrolling, and `/` search where
    /// keystrokes build the query (Enter jumps to the first match, Esc cancels). With a query
    /// active, `n`/`N` cycle matches and the matching lines are highlighted.
    fn man_key(&mut self, key: &Key, text: Option<&str>) {
        let page = MAN_VISIBLE.saturating_sub(1).max(1);
        // Search input mode: build the query live, then confirm/cancel.
        if self.man_searching {
            match key {
                Key::Named(NamedKey::Escape) => {
                    self.man_searching = false;
                    self.man_query.clear();
                    self.request_redraw();
                }
                Key::Named(NamedKey::Enter) => {
                    self.man_searching = false;
                    self.man_jump(true);
                }
                Key::Named(NamedKey::Backspace) => {
                    self.man_query.pop();
                    self.request_redraw();
                }
                _ => {
                    if let Some(t) = text {
                        let add: String = t.chars().filter(|c| !c.is_control()).collect();
                        if !add.is_empty() {
                            self.man_query.push_str(&add);
                            self.request_redraw();
                        }
                    }
                }
            }
            return;
        }
        match key {
            Key::Named(NamedKey::Escape) => self.man_close(),
            Key::Named(NamedKey::ArrowDown) => self.man_scroll_by(1, true),
            Key::Named(NamedKey::ArrowUp) => self.man_scroll_by(1, false),
            Key::Named(NamedKey::PageDown) => self.man_scroll_by(page, true),
            Key::Named(NamedKey::PageUp) => self.man_scroll_by(page, false),
            Key::Named(NamedKey::Home) => {
                self.man_scroll = 0;
                self.request_redraw();
            }
            Key::Character(c) if c == "/" => {
                self.man_searching = true;
                self.man_query.clear();
                self.request_redraw();
            }
            Key::Character(c) if c == "n" => self.man_jump(true),
            Key::Character(c) if c == "N" => self.man_jump(false),
            _ => {}
        }
    }

    /// Jump to the next (`forward`) / previous match of `man_query`, wrapping; brings it to the
    /// top of the visible window. No-op with no query or no matches.
    fn man_jump(&mut self, forward: bool) {
        let matches = man_matches(&self.man_lines, &self.man_query);
        if let Some(target) = man_next_match(&matches, self.man_scroll, forward) {
            let max = self.man_lines.len().saturating_sub(1);
            self.man_scroll = target.min(max);
        }
        self.request_redraw();
    }

    fn man_scroll_by(&mut self, delta: usize, down: bool) {
        // Keep at least one line visible; the render clamps the window to what fits.
        let max = self.man_lines.len().saturating_sub(1);
        self.man_scroll = if down {
            (self.man_scroll + delta).min(max)
        } else {
            self.man_scroll.saturating_sub(delta)
        };
        self.request_redraw();
    }

    /// Decorate the last `ps aux` output into a panel (spec-ps-native-1a.md). Scrapes the
    /// buffer, hands the last `ps aux` block to the headless decorator, and shows the quiet
    /// model — or a one-line reason when it's off / too narrow / not found. Read-only: it
    /// never runs anything and never mutates the scrollback.
    fn ps_open(&mut self) {
        // A live overlay is never open here (modal ones capture keys first); close the
        // other bottom panels so the ps panel owns the band.
        self.man_on = false;
        self.preview_on = false;
        self.ps_scroll = 0;
        self.ps_sort = PsSort::Order;
        self.ps_on = true;

        let cfg = load_config();
        let thresholds = WidthThresholds {
            min_width: cfg.enhance.min_width,
            min_width_bars: cfg.enhance.min_width_bars,
            min_width_inspector: cfg.enhance.min_width_inspector,
        };
        self.ps_level = resolve_level(ps_level(cfg.enhance.ps), self.cols, &thresholds);
        if self.ps_level == Level::Off {
            self.ps_view = Some(PsView::Message(
                if cfg.enhance.ps == sampa_config::PsEnhance::Off {
                    "ps enhancement is off — set `ps` under [enhance] to quiet.".into()
                } else {
                    format!(
                        "Terminal too narrow for ps enhancement (need ≥ {} cols, have {}).",
                        cfg.enhance.min_width, self.cols
                    )
                },
            ));
            self.request_redraw();
            return;
        }

        // Scrape history + screen, then isolate the *last* `ps aux` block (the decorator
        // reads top-down from the first header it sees, so trim to the most recent one).
        let block = {
            let Ok(g) = self.state.lock() else {
                self.ps_view = None;
                self.ps_on = false;
                return;
            };
            if g.term.mode().contains(TermMode::ALT_SCREEN) {
                // A full-screen app (pager, htop…) owns the screen — no scrollback to read.
                self.ps_view = Some(PsView::Message(
                    "Not available while a full-screen app is running.".into(),
                ));
                self.request_redraw();
                return;
            }
            let full = scrape_scrollback(&g.term);
            drop(g);
            let lines: Vec<&str> = full.lines().collect();
            lines
                .iter()
                .rposition(|l| matches!(header_kind(l), Some(HeaderKind::Aux)))
                .map(|i| {
                    // Restore tty-truncated kernel brackets so the decorator folds them.
                    let mut b = String::new();
                    for l in &lines[i..] {
                        b.push_str(&repair_truncated_kernel(l));
                        b.push('\n');
                    }
                    b
                })
        };

        self.ps_groups = Vec::new();
        self.ps_collapsed = Vec::new();
        self.ps_desc = std::collections::HashMap::new();
        self.ps_sel = 0;
        self.ps_detail = None;
        self.ps_filter.clear();
        self.ps_filter_editing = false;
        self.ps_view = Some(match block.as_deref().and_then(decorate_scrollback) {
            Some(quiet) => {
                // 1c inspector: bucket into provenance groups (spec §6) and seed selection.
                if self.ps_level == Level::Inspector {
                    self.ps_groups = group_rows(&quiet.rows);
                    self.ps_collapsed = vec![false; self.ps_groups.len()];
                    // Selection starts on the first group header, so no row detail yet.
                }
                // One batched lookup per open, not per frame: the table is static until
                // the panel is reopened, and the descriptions with it.
                let named: Vec<(String, String)> =
                    quiet.rows.iter().map(|r| (r.pid.clone(), r.command.clone())).collect();
                self.ps_desc = ps_describe(&named);
                PsView::Table(Box::new(quiet))
            }
            None => PsView::Message(
                "No `ps aux` output found in the buffer — run `ps aux`, then press the key again.".into(),
            ),
        });
        self.request_redraw();
    }

    fn ps_close(&mut self) {
        self.ps_on = false;
        self.ps_view = None;
        self.ps_groups = Vec::new();
        self.ps_collapsed = Vec::new();
        self.ps_desc = std::collections::HashMap::new();
        self.ps_detail = None;
        self.ps_filter.clear();
        self.ps_filter_editing = false;
        self.request_redraw();
    }

    /// Bars are a 1b feature — active from the resolved `Bars` level up (spec §5). At the
    /// `Inspector` level the grouped view draws its own rows, so bars stay in the flat path.
    fn ps_has_bars(&self) -> bool {
        self.ps_level == Level::Bars
    }

    /// The 1c grouped inspector is active only at the resolved `Inspector` level with groups
    /// (spec §6, ≥ `min_width_inspector`).
    fn ps_is_inspector(&self) -> bool {
        self.ps_level == Level::Inspector && !self.ps_groups.is_empty()
    }

    /// The rendered line list for the current view — fetches the `Quiet` from `ps_view`.
    fn ps_current_vlines(&self) -> Vec<PsVLine> {
        match self.ps_view.as_ref() {
            Some(PsView::Table(q)) => self.ps_vlines_for(q),
            _ => Vec::new(),
        }
    }

    /// The rendered line list: each group's header, then its rows unless collapsed. When a
    /// `/` filter is active (spec §6) only rows matching command/user are kept, empty groups
    /// are dropped, and collapse is ignored so matches are always visible.
    fn ps_vlines_for(&self, q: &Quiet) -> Vec<PsVLine> {
        let filter = (!self.ps_filter.is_empty()).then(|| self.ps_filter.to_lowercase());
        let keep = |ri: usize| -> bool {
            match &filter {
                None => true,
                Some(f) => q.rows.get(ri).is_some_and(|r| {
                    r.command.to_lowercase().contains(f) || r.user.to_lowercase().contains(f)
                }),
            }
        };
        let mut v = Vec::new();
        for (gi, g) in self.ps_groups.iter().enumerate() {
            let rows: Vec<usize> = g.rows.iter().copied().filter(|&ri| keep(ri)).collect();
            if filter.is_some() && rows.is_empty() {
                continue; // hide groups with no match
            }
            v.push(PsVLine::Header(gi));
            let collapsed = filter.is_none() && self.ps_collapsed.get(gi).copied().unwrap_or(false);
            if !collapsed {
                v.extend(rows.into_iter().map(|ri| PsVLine::Row(gi, ri)));
            }
        }
        v
    }

    /// Refresh the cached detail for the selected row via a read-only `ps -o … -p <pid>`
    /// enrich query (spec §6 detail pane). No-op (and clears) when the selection is a group
    /// header, and cached while the selected pid is unchanged.
    fn ps_refresh_detail(&mut self) {
        let pid = if let Some(PsView::Table(q)) = self.ps_view.as_ref() {
            match self.ps_vlines_for(q).get(self.ps_sel).copied() {
                Some(PsVLine::Row(_, ri)) => q.rows.get(ri).and_then(|r| r.pid.parse::<u32>().ok()),
                _ => None,
            }
        } else {
            None
        };
        let Some(pid) = pid else {
            self.ps_detail = None;
            return;
        };
        if self.ps_detail.as_ref().map(|(p, _)| *p) == Some(pid) {
            return; // already cached for this pid
        }
        let detail = std::process::Command::new("ps")
            .args(["-o", ENRICH_FORMAT, "-p", &pid.to_string()])
            .output()
            .ok()
            .and_then(|o| parse_enrich(&String::from_utf8_lossy(&o.stdout)).into_iter().next());
        self.ps_detail = detail.map(|d| (pid, d));
    }

    /// Keys for the 1c grouped inspector (spec §6): move/collapse selection, the detail
    /// pane follows, and `k`/`y`/`Y` compose an insert-never-run signal or copy.
    fn ps_inspector_key(&mut self, key: &Key) {
        // Filter-editing mode captures keystrokes into the `/` query (spec §6).
        if self.ps_filter_editing {
            self.ps_filter_key(key);
            return;
        }
        let vlines = self.ps_current_vlines();
        let n = vlines.len();
        // Group index of the current line, for collapse/expand on either a header or a row.
        let cur_group = vlines.get(self.ps_sel).map(|v| match v {
            PsVLine::Header(gi) | PsVLine::Row(gi, _) => *gi,
        });
        let page = PS_VISIBLE.saturating_sub(4).max(1);
        let mut moved = false;
        match key {
            Key::Named(NamedKey::Escape) => {
                // Esc clears an applied filter first, then closes the panel.
                if self.ps_filter.is_empty() {
                    self.ps_close();
                } else {
                    self.ps_filter.clear();
                    self.ps_sel = 0;
                    self.ps_refresh_detail();
                    self.request_redraw();
                }
                return;
            }
            Key::Named(NamedKey::ArrowDown) => {
                self.ps_sel = (self.ps_sel + 1).min(n.saturating_sub(1));
                moved = true;
            }
            Key::Named(NamedKey::ArrowUp) => {
                self.ps_sel = self.ps_sel.saturating_sub(1);
                moved = true;
            }
            Key::Named(NamedKey::PageDown) => {
                self.ps_sel = (self.ps_sel + page).min(n.saturating_sub(1));
                moved = true;
            }
            Key::Named(NamedKey::PageUp) => {
                self.ps_sel = self.ps_sel.saturating_sub(page);
                moved = true;
            }
            Key::Named(NamedKey::ArrowLeft) => self.ps_set_collapsed(cur_group, true),
            Key::Named(NamedKey::ArrowRight) => self.ps_set_collapsed(cur_group, false),
            Key::Named(NamedKey::Enter) => {
                // Toggle collapse when on a header.
                if let Some(PsVLine::Header(gi)) = vlines.get(self.ps_sel).copied() {
                    let c = self.ps_collapsed.get(gi).copied().unwrap_or(false);
                    self.ps_set_collapsed(Some(gi), !c);
                }
            }
            Key::Character(s) => match s.as_str() {
                "j" => {
                    self.ps_sel = (self.ps_sel + 1).min(n.saturating_sub(1));
                    moved = true;
                }
                "k" => self.ps_signal_kill(),
                "h" => self.ps_set_collapsed(cur_group, true),
                "l" => self.ps_set_collapsed(cur_group, false),
                "y" => self.ps_copy_selected(false),
                "Y" => self.ps_copy_selected(true),
                "/" => {
                    // Enter filter-editing mode; keep any existing query to refine it.
                    self.ps_filter_editing = true;
                    self.request_redraw();
                    return;
                }
                "q" => {
                    self.ps_close();
                    return;
                }
                _ => {}
            },
            _ => {}
        }
        if moved {
            self.ps_refresh_detail();
        }
        self.request_redraw();
    }

    /// Keystrokes while the `/` filter is being typed (spec §6): printable chars extend the
    /// query, Backspace trims it, Enter applies it (back to navigation), Esc cancels it.
    fn ps_filter_key(&mut self, key: &Key) {
        match key {
            Key::Named(NamedKey::Enter) => self.ps_filter_editing = false,
            Key::Named(NamedKey::Escape) => {
                self.ps_filter.clear();
                self.ps_filter_editing = false;
                self.ps_sel = 0;
                self.ps_refresh_detail();
            }
            Key::Named(NamedKey::Backspace) => {
                self.ps_filter.pop();
                self.ps_sel = 0;
                self.ps_refresh_detail();
            }
            Key::Character(s) if !s.is_empty() && !s.chars().any(char::is_control) => {
                self.ps_filter.push_str(s);
                self.ps_sel = 0;
                self.ps_refresh_detail();
            }
            _ => {}
        }
        self.request_redraw();
    }

    /// Collapse/expand a group and re-anchor the selection on its header line.
    fn ps_set_collapsed(&mut self, group: Option<usize>, collapsed: bool) {
        let Some(gi) = group else { return };
        if let Some(slot) = self.ps_collapsed.get_mut(gi) {
            *slot = collapsed;
        }
        // Land the selection on the group's header (its row window just changed).
        if let Some(pos) = self
            .ps_current_vlines()
            .iter()
            .position(|v| matches!(v, PsVLine::Header(g) if *g == gi))
        {
            self.ps_sel = pos;
        }
        self.ps_refresh_detail();
    }

    /// `k` — compose `kill <pid>` at the prompt without running it (spec §6; the exact
    /// insert-never-run boundary the palette and AI honour). Closes the panel so the user
    /// sees the composed command in their own shell.
    fn ps_signal_kill(&mut self) {
        if let Some(pid) = self.ps_selected_pid() {
            self.pty_write(format!("kill {pid} ").as_bytes());
            self.scroll(Scroll::Bottom);
            self.ps_close();
        }
    }

    /// Index into `q.rows` of whatever the selection is on, in whichever layout is live.
    ///
    /// The two layouts index different things — the inspector's `ps_sel` is a position in
    /// the visual-line list (headers included, so it can be on no row at all), the flat
    /// table's is a position in the live sort order — and everything that acts on the
    /// selection goes through here so the two can never be confused for one another.
    fn ps_selected_row(&self) -> Option<usize> {
        let Some(PsView::Table(q)) = self.ps_view.as_ref() else {
            return None;
        };
        if self.ps_is_inspector() {
            match self.ps_vlines_for(q).get(self.ps_sel).copied() {
                Some(PsVLine::Row(_, ri)) => Some(ri),
                _ => None, // a group header selects no process
            }
        } else {
            ps_sort_order(&q.rows, self.ps_sort).get(self.ps_sel).copied()
        }
    }

    /// `y`/`Y` — copy the selected row's PID, or its command.
    ///
    /// Not the *full* command line: this panel decorates text already in the scrollback,
    /// and `ps aux` truncates `COMMAND` to the terminal width itself, when it ran — so
    /// `/usr/lib/systemd/systemd --switched-root` may only ever have been written as
    /// `/usr/lib/systemd/systemd --s`, and no amount of reading the buffer brings the rest
    /// back. `ps -p <pid> -o args=` is the way to that, which is what `y` is for.
    ///
    /// This copies `r.command` while the row renders `truncate_chars(&r.command, budget)`,
    /// so in principle the copy escapes *this* panel's truncation too — but the panel drops
    /// `VSZ`, `TTY` and `TIME`, leaving its `COMMAND` column some 25 cells wider than what
    /// `ps aux` left, so the scraped string nearly always fits whole and the two agree.
    /// Measured: at 75 columns both were the same 28 characters. Do not describe `Y` as
    /// giving more than the row shows.
    fn ps_copy_selected(&mut self, full_command: bool) {
        let text = self.ps_selected_row().and_then(|ri| {
            let Some(PsView::Table(q)) = self.ps_view.as_ref() else {
                return None;
            };
            q.rows
                .get(ri)
                .map(|r| if full_command { r.command.clone() } else { r.pid.clone() })
        });
        if let (Some(text), Some(clip)) = (text, self.clipboard.as_mut()) {
            let _ = clip.set_text(text);
        }
    }

    /// The selected row's pid, if the selection is on a row (not a group header).
    fn ps_selected_pid(&self) -> Option<u32> {
        let ri = self.ps_selected_row()?;
        let Some(PsView::Table(q)) = self.ps_view.as_ref() else {
            return None;
        };
        q.rows.get(ri).and_then(|r| r.pid.parse::<u32>().ok())
    }

    fn ps_key(&mut self, key: &Key) {
        if self.ps_is_inspector() {
            self.ps_inspector_key(key);
            return;
        }
        let page = PS_VISIBLE.saturating_sub(2).max(1);
        let step = match key {
            Key::Named(NamedKey::ArrowDown) => Some(PsStep::Down),
            Key::Named(NamedKey::ArrowUp) => Some(PsStep::Up),
            Key::Named(NamedKey::PageDown) => Some(PsStep::PageDown),
            Key::Named(NamedKey::PageUp) => Some(PsStep::PageUp),
            Key::Named(NamedKey::Home) => Some(PsStep::First),
            Key::Named(NamedKey::End) => Some(PsStep::Last),
            // `j` moves down, as it does in the inspector. There is deliberately no `k`
            // for "up": `k` signals, and a key that kills must not be one a vim reflex
            // reaches for while scrolling.
            Key::Character(c) if c.as_str() == "j" => Some(PsStep::Down),
            _ => None,
        };
        if let Some(step) = step {
            self.ps_move(step, page);
            return;
        }
        match key {
            Key::Named(NamedKey::Escape) => self.ps_close(),
            Key::Character(c) => match c.as_str() {
                // Same three as the inspector (spec §6), so the keys do not change
                // meaning when a window resize steps the level up or down.
                "y" => self.ps_copy_selected(false),
                "Y" => self.ps_copy_selected(true),
                "k" => self.ps_signal_kill(),
                "q" => self.ps_close(),
                // Live sort (1b): re-order without re-running. Toggling a key back to
                // itself restores the printed `ps` order.
                "c" | "C" | "m" | "M" | "p" | "P" if self.ps_has_bars() => {
                    let next = match c.as_str() {
                        "c" | "C" => PsSort::Cpu,
                        "m" | "M" => PsSort::Mem,
                        _ => PsSort::Pid,
                    };
                    self.ps_resort(if self.ps_sort == next { PsSort::Order } else { next });
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// Move the flat table's selection and scroll only as far as it takes to keep it in
    /// view (spec §5).
    fn ps_move(&mut self, step: PsStep, page: usize) {
        let rows = match self.ps_view.as_ref() {
            Some(PsView::Table(q)) => q.rows.len(),
            _ => 0,
        };
        // The folded-kernel summary is a stop, not a process. Stepping has to reach it or
        // it becomes unreachable — it sits below the last row, so a selection that stopped
        // at the last *process* would pin the window one line short of it forever, and the
        // line states its own count and how to unfold it (spec §4). Landing on it selects
        // no process, so `y`/`k` do nothing there, exactly as on a group header in 1c.
        let total = rows + usize::from(self.ps_kernel_line());
        self.ps_sel = ps_step(self.ps_sel, total, page, step);
        self.ps_scroll =
            scroll_into_view(self.ps_sel, self.ps_scroll, PS_VISIBLE.saturating_sub(1), total);
        self.request_redraw();
    }

    /// Whether the table carries a folded-kernel summary line under the rows.
    fn ps_kernel_line(&self) -> bool {
        matches!(self.ps_view.as_ref(), Some(PsView::Table(q)) if q.kernel_summary().is_some())
    }

    /// Switch the live sort, carrying the selection with the process it was on rather than
    /// leaving it on whatever row inherits the position (spec §5).
    fn ps_resort(&mut self, sort: PsSort) {
        let row = self.ps_selected_row();
        // The kernel summary is the last line whatever the sort, so a selection resting on
        // it stays there rather than being thrown to the top by `ps_resel`'s "gone" case.
        let on_summary = row.is_none() && self.ps_kernel_line();
        self.ps_sort = sort;
        let order = match self.ps_view.as_ref() {
            Some(PsView::Table(q)) => ps_sort_order(&q.rows, self.ps_sort),
            _ => Vec::new(),
        };
        self.ps_sel = if on_summary { order.len() } else { ps_resel(&order, row) };
        let total = order.len() + usize::from(self.ps_kernel_line());
        self.ps_scroll =
            scroll_into_view(self.ps_sel, self.ps_scroll, PS_VISIBLE.saturating_sub(1), total);
        self.request_redraw();
    }

    /// Build the ps panel's `(title, body, spans)` from the decorated model: an aligned
    /// monospace table (pinned column header + the visible `ps_scroll` window of rows +
    /// the folded-kernel summary), with `%CPU`/`%MEM` heat-coloured per spec §7. At level
    /// 1b (`ps_has_bars`) each percentage carries an 8-cell signal bar (spec §5) and the
    /// rows follow the live `ps_sort` order.
    fn ps_render(&self, q: &Quiet, visible: usize) -> (String, String, Vec<BodySpan>) {
        if self.ps_is_inspector() {
            return self.ps_render_inspector(q, visible);
        }
        let fg = self.theme.fg;
        let muted = blend(self.theme.bg, self.theme.fg, 0.55);
        let no_color = std::env::var_os("NO_COLOR").is_some();
        let bars = self.ps_has_bars();

        // Column widths from the data (header labels set the floor); USER is capped.
        let (mut w_pid, mut w_user, mut w_cpu, mut w_mem, mut w_rss, mut w_start) =
            (3usize, 4usize, 4usize, 4usize, 3usize, 5usize);
        for r in &q.rows {
            w_pid = w_pid.max(r.pid.chars().count());
            w_user = w_user.max(r.user.chars().count());
            w_cpu = w_cpu.max(r.cpu.chars().count());
            w_mem = w_mem.max(r.mem.chars().count());
            w_rss = w_rss.max(r.rss.chars().count());
            w_start = w_start.max(r.start.chars().count());
        }
        w_user = w_user.min(12);
        // Each bar (level 1b) adds its 8 cells + a leading space after the percentage.
        let bar_w = if bars { sampa_ps_decorate::BAR_CELLS + 1 } else { 0 };
        // `+ 2` for the selection caret column, which every line now carries.
        let fixed =
            2 + w_pid + 1 + w_user + 1 + w_cpu + bar_w + 1 + w_mem + bar_w + 1 + w_rss + 1 + w_start + 1;
        let spare = (self.cols as usize).saturating_sub(fixed).max(8);
        // DESC is dropped outright below the width threshold, the same step-down rule §8
        // applies to bars and the inspector — and again by `desc_split` when what is left
        // after COMMAND's floor is too little to say anything in.
        let (cmd_budget, desc_w) = if self.cols >= PS_MIN_WIDTH_DESC {
            desc_split(spare)
        } else {
            (spare, 0)
        };
        let cmd_budget = cmd_budget.max(8);
        // `+ 1` for the space before it; zero width means the column is not drawn at all.
        let desc_for = |r: &sampa_ps_decorate::QuietRow| -> String {
            if desc_w == 0 {
                return String::new();
            }
            let d = lookup_name(&r.pid, &r.command)
                .and_then(|n| self.ps_desc.get(&n))
                .map(|d| truncate_chars(d, desc_w))
                .unwrap_or_default();
            format!(" {d}")
        };

        // Pad COMMAND to the widest one actually drawn, not to its whole budget: `ps` has
        // usually already cut these short, and padding to the budget strands DESCRIPTION
        // at the far right of a gap nothing fills. Capped at the budget, floored so the
        // header's own label still fits.
        let cmd_pad = if desc_w == 0 {
            0
        } else {
            q.rows
                .iter()
                .map(|r| truncate_chars(&r.command, cmd_budget).chars().count())
                .max()
                .unwrap_or(0)
                .clamp("COMMAND".len(), cmd_budget)
        };
        // Pinned column header (muted, bold). The bar columns are unlabelled spacers.
        let gap = |on: bool| if on { format!(" {:bw$}", "", bw = sampa_ps_decorate::BAR_CELLS) } else { String::new() };
        let header = format!(
            "  {:>wp$} {:<wu$} {:>wc$}{cb} {:>wm$}{mb} {:>wr$} {:<ws$} {:<wq$}{}",
            "PID", "USER", "%CPU", "%MEM", "RSS", "START", "COMMAND",
            if desc_w == 0 { "" } else { " DESCRIPTION" },
            wp = w_pid, wu = w_user, wc = w_cpu, wm = w_mem, wr = w_rss, ws = w_start,
            wq = cmd_pad,
            cb = gap(bars), mb = gap(bars),
        );

        // Per-row bars scaled to the column max across the whole set (spec §5), computed on
        // the printed order so the scale is stable regardless of the live sort.
        let bar_pairs = bars.then(|| sampa_ps_decorate::bars_for(q));

        // Display order: printed `ps` sequence, or the live sort (spec §5).
        let order = ps_sort_order(&q.rows, self.ps_sort);

        // One `Vec<BodySpan>` per data line (rows in display order, then the summary).
        let accent = self.theme.cursor;
        let mut rows: Vec<Vec<BodySpan>> = Vec::with_capacity(q.rows.len() + 1);
        for (pos, &i) in order.iter().enumerate() {
            let r = &q.rows[i];
            let user = truncate_chars(&r.user, w_user);
            let cmd = truncate_chars(&r.command, cmd_budget);
            let cpu_c = heat_band(r.cpu_val, r.cpu == "–", no_color, fg, muted);
            let mem_c = heat_band(r.mem_val, r.mem == "–", no_color, fg, muted);
            // The caret is the only mark of the selection here: the flat table is plain
            // text that survives a copy (spec §4), so the row is not given a background.
            let selected = pos == self.ps_sel;
            let caret = if selected { "❯ " } else { "  " };
            let name_c = if selected { accent } else { fg };
            let mut line: Vec<BodySpan> = vec![
                (
                    format!("{caret}{:>wp$} {:<wu$} ", r.pid, user, wp = w_pid, wu = w_user),
                    name_c, false, false,
                ),
                (format!("{:>wc$}", r.cpu, wc = w_cpu), cpu_c, false, false),
            ];
            if let Some(bp) = &bar_pairs {
                line.push((format!(" {}", bp[i].0), cpu_c, false, false));
            }
            line.push((" ".to_string(), fg, false, false));
            line.push((format!("{:>wm$}", r.mem, wm = w_mem), mem_c, false, false));
            if let Some(bp) = &bar_pairs {
                line.push((format!(" {}", bp[i].1), mem_c, false, false));
            }
            let desc = desc_for(r);
            // COMMAND is padded to its budget only when a DESC follows it, so the
            // descriptions line up; without one it stays ragged as before.
            let cmd_cell =
                if desc.is_empty() { cmd } else { format!("{cmd:<w$}", w = cmd_pad) };
            line.push((
                format!(" {:>wr$} {:<ws$} {cmd_cell}", r.rss, r.start, wr = w_rss, ws = w_start),
                fg, false, false,
            ));
            if !desc.is_empty() {
                // Muted: it is context for the command, not a column to read first.
                line.push((desc, muted, false, false));
            }
            rows.push(line);
        }
        if let Some(sum) = q.kernel_summary() {
            let caret = if self.ps_sel == order.len() { "❯ " } else { "  " };
            rows.push(vec![(format!("{caret}{sum}"), muted, false, true)]);
        }

        // Scroll window over the data rows; the header line is always shown on top.
        let total = rows.len();
        let rows_shown = visible.saturating_sub(1);
        // The same rule the arrow keys apply, so a resize that shrinks the panel pulls the
        // selection back into view instead of leaving the caret off-screen.
        let start = scroll_into_view(self.ps_sel, self.ps_scroll, rows_shown, total);
        let end = (start + rows_shown).min(total);

        let mut spans: Vec<BodySpan> = vec![(header, muted, true, false)];
        for line in &rows[start..end] {
            spans.push(("\n".to_string(), fg, false, false));
            spans.extend(line.iter().cloned());
        }
        let body: String = spans.iter().map(|(t, _, _, _)| t.as_str()).collect();

        // Header line: process/kernel counts, then (1b) the CPU denominator + sort + keys.
        let n = q.rows.len();
        let kernel = if q.kernel_count > 0 {
            format!(" · {} kernel folded", q.kernel_count)
        } else {
            String::new()
        };
        let readout = if total > 0 { format!("{}–{}/{}", start + 1, end, total) } else { "0/0".into() };
        let title = if bars {
            // Denominator: %CPU is per-core-summed, so N cores means a 100·N ceiling.
            let cpu_sum: f32 = q.rows.iter().map(|r| r.cpu_val).sum();
            let cores = std::thread::available_parallelism().map(|c| c.get()).unwrap_or(1);
            format!(
                "ps aux — {} proc{} · CPU {:.1}% of {}%   {}   ·  ↑↓ select · y/Y copy · k kill · c/m/p sort ({}) · Esc",
                n, kernel, cpu_sum, cores * 100, readout, self.ps_sort.label(),
            )
        } else {
            format!(
                "ps aux — {} process{}{}   {}   ·  ↑↓ select · y/Y copy · k kill · Esc",
                n, if n == 1 { "" } else { "es" }, kernel, readout,
            )
        };
        (title, body, spans)
    }

    /// Render the 1c grouped inspector (spec §6): provenance groups with CPU/RSS subtotals,
    /// collapsible, a moving selection, and a detail pane for the selected row.
    fn ps_render_inspector(&self, q: &Quiet, visible: usize) -> (String, String, Vec<BodySpan>) {
        let fg = self.theme.fg;
        let muted = blend(self.theme.bg, self.theme.fg, 0.55);
        let accent = self.theme.cursor;
        let no_color = std::env::var_os("NO_COLOR").is_some();

        // Row column widths across the whole set (headers aren't columnar).
        let (mut w_pid, mut w_user, mut w_cpu, mut w_mem, mut w_rss) = (3usize, 4, 4, 4, 3);
        for r in &q.rows {
            w_pid = w_pid.max(r.pid.chars().count());
            w_user = w_user.max(r.user.chars().count());
            w_cpu = w_cpu.max(r.cpu.chars().count());
            w_mem = w_mem.max(r.mem.chars().count());
            w_rss = w_rss.max(r.rss.chars().count());
        }
        w_user = w_user.min(12);
        let fixed = 2 + w_pid + 1 + w_user + 1 + w_cpu + 1 + w_mem + 1 + w_rss + 1;
        let cmd_budget = (self.cols as usize).saturating_sub(fixed).max(8);

        // Window over the visual lines, keeping the selection in view (detail pane reserved).
        let vlines = self.ps_vlines_for(q);
        let len = vlines.len();
        let list_rows = visible.saturating_sub(3).max(1);
        let start = if len <= list_rows {
            0
        } else {
            self.ps_sel.saturating_sub(list_rows / 2).min(len - list_rows)
        };
        let end = (start + list_rows).min(len);

        let mut spans: Vec<BodySpan> = Vec::new();
        for (row_n, vl) in vlines[start..end].iter().enumerate() {
            let idx = start + row_n;
            let selected = idx == self.ps_sel;
            let caret = if selected { "❯ " } else { "  " };
            if row_n > 0 {
                spans.push(("\n".to_string(), fg, false, false));
            }
            match *vl {
                PsVLine::Header(gi) => {
                    let g = &self.ps_groups[gi];
                    let arrow = if self.ps_collapsed.get(gi).copied().unwrap_or(false) {
                        "▸"
                    } else {
                        "▾"
                    };
                    let col = if selected { accent } else { fg };
                    spans.push((
                        format!(
                            "{caret}{arrow} {:<9} {} proc{} · CPU {:.1}% · {}",
                            group_name(g.group), g.count, if g.count == 1 { "" } else { "s" },
                            g.cpu, sampa_ps_decorate::fmt_size_kb(g.rss_kb),
                        ),
                        col, true, false,
                    ));
                }
                PsVLine::Row(_, ri) => {
                    let r = &q.rows[ri];
                    let user = truncate_chars(&r.user, w_user);
                    let cmd = truncate_chars(&r.command, cmd_budget);
                    if selected {
                        // The selection wins the row's colour (no per-cell heat).
                        spans.push((
                            format!(
                                "{caret}{:>wp$} {:<wu$} {:>wc$} {:>wm$} {:>wr$} {}",
                                r.pid, user, r.cpu, r.mem, r.rss, cmd,
                                wp = w_pid, wu = w_user, wc = w_cpu, wm = w_mem, wr = w_rss,
                            ),
                            accent, true, false,
                        ));
                    } else {
                        let cpu_c = heat_band(r.cpu_val, r.cpu == "–", no_color, fg, muted);
                        let mem_c = heat_band(r.mem_val, r.mem == "–", no_color, fg, muted);
                        spans.push((format!("{caret}{:>wp$} {:<wu$} ", r.pid, user, wp = w_pid, wu = w_user), fg, false, false));
                        spans.push((format!("{:>wc$}", r.cpu, wc = w_cpu), cpu_c, false, false));
                        spans.push((" ".to_string(), fg, false, false));
                        spans.push((format!("{:>wm$}", r.mem, wm = w_mem), mem_c, false, false));
                        spans.push((format!(" {:>wr$} {}", r.rss, cmd, wr = w_rss), fg, false, false));
                    }
                }
            }
        }
        // Detail pane — the selected row's enrich fields (spec §6), or the group subtotal.
        spans.push(("\n".to_string(), fg, false, false));
        spans.push((self.ps_detail_line(q), muted, false, true));

        let body: String = spans.iter().map(|(t, _, _, _)| t.as_str()).collect();
        let matched = vlines.iter().filter(|v| matches!(v, PsVLine::Row(..))).count();
        let title = if self.ps_filter_editing {
            format!(
                "ps · inspector — filter: /{}\u{2588}   {} match{}   ·  Enter applies · Esc cancels",
                self.ps_filter, matched, if matched == 1 { "" } else { "es" },
            )
        } else {
            let procs = q.rows.len();
            format!(
                "ps · inspector — {} proc{}{}{}   {}–{}/{}   ·  ↑↓ ←→ move/fold · / filter · k kill · y/Y copy · Esc",
                procs,
                if procs == 1 { "" } else { "s" },
                if q.kernel_count > 0 { format!(" · {} kernel", q.kernel_count) } else { String::new() },
                if self.ps_filter.is_empty() {
                    String::new()
                } else {
                    format!(" · filter “{}” ({} match)", self.ps_filter, matched)
                },
                start + 1, end, len,
            )
        };
        (title, body, spans)
    }

    /// The detail line for the current selection: enrich fields for a row (spec §6 detail
    /// pane), or the CPU/RSS subtotal for a group header.
    fn ps_detail_line(&self, q: &Quiet) -> String {
        match self.ps_vlines_for(q).get(self.ps_sel).copied() {
            Some(PsVLine::Row(_, ri)) => {
                let Some(r) = q.rows.get(ri) else { return String::new() };
                match &self.ps_detail {
                    Some((_, d)) => format!(
                        "↳ pid {} · ppid {} · {} thread{} · {} ({}) · up {} · {}",
                        d.pid, d.ppid, d.threads, if d.threads == 1 { "" } else { "s" },
                        d.state_long, d.state, fmt_etime(d.etimes), r.command,
                    ),
                    None => format!("↳ pid {} · {}", r.pid, r.command),
                }
            }
            Some(PsVLine::Header(gi)) => {
                let g = &self.ps_groups[gi];
                format!(
                    "↳ {} — {} process{}, CPU {:.1}%, RSS {}   · Enter/←→ folds",
                    group_name(g.group), g.count, if g.count == 1 { "" } else { "es" },
                    g.cpu, sampa_ps_decorate::fmt_size_kb(g.rss_kb),
                )
            }
            None => String::new(),
        }
    }

    /// Open the `cd` directory tree picker (spec-cd-tree-picker.md) rooted at the session
    /// cwd. Read-only: it lists directories and, on choose, composes `cd <path>` at the
    /// prompt without running it — never touches the filesystem or the shell.
    fn cd_open(&mut self) {
        let Some(root) = self.session_cwd() else {
            return; // no cwd (e.g. child exited) — nothing to root the tree at
        };
        self.cd_nodes = list_subdirs(&root)
            .into_iter()
            .map(|dir| CdNode { dir, depth: 0, expanded: false })
            .collect();
        self.cd_root = root;
        self.cd_sel = 0;
        self.cd_on = true;
        // Own the overlay slot (the bottom panels are mutually exclusive).
        self.man_on = false;
        self.preview_on = false;
        self.ps_on = false;
        self.request_redraw();
    }

    fn cd_close(&mut self) {
        self.cd_on = false;
        self.cd_nodes = Vec::new();
        self.cd_root.clear();
        self.request_redraw();
    }

    fn cd_key(&mut self, key: &Key) {
        let n = self.cd_nodes.len();
        let page = PS_VISIBLE.saturating_sub(2).max(1);
        match key {
            Key::Named(NamedKey::Escape) => {
                self.cd_close();
                return;
            }
            Key::Named(NamedKey::Enter) => {
                self.cd_choose();
                return;
            }
            Key::Named(NamedKey::ArrowDown) => self.cd_sel = (self.cd_sel + 1).min(n.saturating_sub(1)),
            Key::Named(NamedKey::ArrowUp) => self.cd_sel = self.cd_sel.saturating_sub(1),
            Key::Named(NamedKey::PageDown) => self.cd_sel = (self.cd_sel + page).min(n.saturating_sub(1)),
            Key::Named(NamedKey::PageUp) => self.cd_sel = self.cd_sel.saturating_sub(page),
            Key::Named(NamedKey::Home) => self.cd_sel = 0,
            Key::Named(NamedKey::ArrowRight) => self.cd_expand(),
            Key::Named(NamedKey::ArrowLeft) => self.cd_collapse(),
            Key::Character(s) => match s.as_str() {
                "j" => self.cd_sel = (self.cd_sel + 1).min(n.saturating_sub(1)),
                "k" => self.cd_sel = self.cd_sel.saturating_sub(1),
                "l" => self.cd_expand(),
                "h" => self.cd_collapse(),
                _ => return,
            },
            _ => return,
        }
        self.request_redraw();
    }

    /// `→`/`l` — expand the selected directory (loads its children lazily on first expand);
    /// if it's already open, step into its first child.
    fn cd_expand(&mut self) {
        let Some(node) = self.cd_nodes.get(self.cd_sel) else { return };
        if node.expanded {
            if self.cd_sel + 1 < self.cd_nodes.len()
                && self.cd_nodes[self.cd_sel + 1].depth > node.depth
            {
                self.cd_sel += 1; // step into the first child
            }
            return;
        }
        let (path, depth) = (node.dir.path.clone(), node.depth);
        let children: Vec<CdNode> = list_subdirs(&path)
            .into_iter()
            .map(|dir| CdNode { dir, depth: depth + 1, expanded: false })
            .collect();
        self.cd_nodes[self.cd_sel].expanded = true;
        let at = self.cd_sel + 1;
        self.cd_nodes.splice(at..at, children);
    }

    /// `←`/`h` — collapse the selected directory (drops its descendants from the list); if
    /// it's a leaf/closed, jump to its parent instead.
    fn cd_collapse(&mut self) {
        let Some(node) = self.cd_nodes.get(self.cd_sel) else { return };
        let depth = node.depth;
        if node.expanded {
            self.cd_nodes[self.cd_sel].expanded = false;
            let start = self.cd_sel + 1;
            let mut end = start;
            while end < self.cd_nodes.len() && self.cd_nodes[end].depth > depth {
                end += 1;
            }
            self.cd_nodes.drain(start..end);
        } else if depth > 0 {
            // Jump to the parent (nearest preceding node at a shallower depth).
            if let Some(p) = (0..self.cd_sel).rev().find(|&i| self.cd_nodes[i].depth < depth) {
                self.cd_sel = p;
            }
        }
    }

    /// `Enter` — compose `cd <path>` at the prompt and close (insert-never-run, spec §5):
    /// the path is relativised to the root, shell-quoted if needed, and the user's typed
    /// line is erased first so a partial `cd foo` is replaced cleanly.
    fn cd_choose(&mut self) {
        let Some(node) = self.cd_nodes.get(self.cd_sel) else {
            self.cd_close();
            return;
        };
        let arg = shell_quote(&relativize(&self.cd_root, &node.dir.path));
        // Clear the whole input line, then compose — no newline, so the shell doesn't run
        // it. Ctrl+E (to end of line) then Ctrl+U (kill line) clears it exactly in both bash
        // and zsh emacs mode; a counted-backspace erase mis-sized on a trailing space, a
        // non-end cursor, or an OSC-133 off-by-one, leaving a stray char (`cd ` → `ccd …`).
        self.pty_write(b"\x05\x15");
        self.pty_write(format!("cd {arg} ").as_bytes());
        self.scroll(Scroll::Bottom);
        self.cd_close();
    }

    /// Build the `cd` picker's `(title, body, spans)`: an indented directory tree with a
    /// caret on the selection, a `▾`/`▸` twisty per node, windowed to what fits.
    fn cd_render(&self, visible: usize) -> (String, String, Vec<BodySpan>) {
        let fg = self.theme.fg;
        let muted = blend(self.theme.bg, self.theme.fg, 0.55);
        let accent = self.theme.cursor;
        let n = self.cd_nodes.len();
        let start = if n <= visible {
            0
        } else {
            self.cd_sel.saturating_sub(visible / 2).min(n - visible)
        };
        let end = (start + visible).min(n);

        let mut spans: Vec<BodySpan> = Vec::new();
        if n == 0 {
            spans.push(("  (no subdirectories here)".to_string(), muted, false, true));
        }
        for (row_n, node) in self.cd_nodes[start..end].iter().enumerate() {
            let idx = start + row_n;
            if row_n > 0 {
                spans.push(("\n".to_string(), fg, false, false));
            }
            let caret = if idx == self.cd_sel { "❯ " } else { "  " };
            let indent = "  ".repeat(node.depth);
            let twisty = if node.expanded { "▾" } else { "▸" };
            let col = if idx == self.cd_sel { accent } else { fg };
            spans.push((
                format!("{caret}{indent}{twisty} {}", node.dir.name),
                col,
                idx == self.cd_sel,
                false,
            ));
        }
        let body: String = spans.iter().map(|(t, _, _, _)| t.as_str()).collect();
        let root_disp = self.cd_root.replace(
            &std::env::var("HOME").unwrap_or_default(),
            "~",
        );
        let title = format!(
            "cd — {}   {} dir{}   {}   ·  ↑↓ move · →← open/close · Enter choose · Esc",
            root_disp,
            n,
            if n == 1 { "" } else { "s" },
            if n > 0 { format!("{}/{}", self.cd_sel + 1, n) } else { "0/0".into() },
        );
        (title, body, spans)
    }

    /// Open the `du` disk-usage treemap (spec-du-treemap.md): scan the session cwd with a
    /// read-only, timeout-bounded `du` on a background thread, then render the parsed tree
    /// as a squarified treemap. Read-only; the one side effect it offers is composing a
    /// `cd` at the prompt (never run).
    fn du_open(&mut self) {
        self.man_on = false;
        self.preview_on = false;
        self.ps_on = false;
        self.cd_on = false;
        self.du_on = true;
        self.du_root = None;
        self.du_zoom.clear();
        self.du_boxes.clear();
        self.du_arcs.clear();
        self.du_hover = None;
        self.du_focus = None;

        let Some(cwd) = self.session_cwd() else {
            self.du_msg = Some("Can't determine the current directory.".into());
            self.request_redraw();
            return;
        };
        self.du_msg = Some(format!("scanning {cwd} …"));
        self.du_scanning = Some(0);
        self.du_note = None;
        self.request_redraw();
        let gen = self.du_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let proxy = self.proxy.clone();
        // The scan thread watches this same counter: closing the overlay or re-scanning
        // bumps it, and the walk is killed instead of running on unseen.
        let shared = std::sync::Arc::clone(&self.du_gen);
        std::thread::spawn(move || stream_du(&cwd, gen, shared, proxy));
    }

    fn du_close(&mut self) {
        self.du_on = false;
        self.du_hub = None;
        self.du_root = None;
        self.du_zoom.clear();
        self.du_boxes.clear();
        self.du_arcs.clear();
        self.du_hover = None;
        self.du_focus = None;
        self.du_msg = None;
        self.du_scanning = None;
        self.du_note = None;
        // Bumping the token tells a scan still walking the tree to kill its `du` and stop.
        self.du_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.request_redraw();
    }

    /// Deliver a background `du` result, unless stale (gen bumped) or the overlay closed.
    fn du_ready(&mut self, gen: u64, result: Result<DuNode, String>) {
        if !self.du_on || gen != self.du_gen.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.du_scanning = None;
        match result {
            Ok(root) => {
                // Keep the zoom the user set while the scan was running (by path — the
                // indices move as rows land), rather than snapping them back to the root.
                let here = self.du_zoom_path();
                self.du_root = Some(root);
                self.du_rezoom(&here);
                self.du_msg = None;
                self.du_note = None;
            }
            Err(e) => {
                self.du_root = None;
                self.du_msg = Some(e);
            }
        }
        self.request_redraw();
    }

    /// Deliver the tree a running scan has so far. `note`, when set, means this is the last
    /// one and the tree is incomplete.
    fn du_progress(&mut self, gen: u64, tree: DuNode, dirs: usize, note: Option<String>) {
        if !self.du_on || gen != self.du_gen.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let here = self.du_zoom_path();
        self.du_root = Some(tree);
        self.du_rezoom(&here);
        self.du_msg = None;
        self.du_scanning = if note.is_some() { None } else { Some(dirs) };
        if note.is_some() {
            self.du_note = note;
        }
        self.request_redraw();
    }

    /// The names from the root to the current view. The zoom is stored as child *indices*,
    /// which a mid-scan update invalidates the moment two siblings swap places — so it is
    /// re-derived by name after every update rather than carried across one.
    fn du_zoom_path(&self) -> Vec<String> {
        let mut names = Vec::new();
        let Some(mut node) = self.du_root.as_ref() else { return names };
        for &i in &self.du_zoom {
            match node.children.get(i) {
                Some(c) => {
                    names.push(c.name.clone());
                    node = c;
                }
                None => break,
            }
        }
        names
    }

    /// Point `du_zoom` back at `names` in the tree now held, stopping at the deepest one
    /// that still exists (a directory can only appear, never vanish, mid-scan — but the
    /// view must stay valid if it ever does).
    fn du_rezoom(&mut self, names: &[String]) {
        let mut zoom = Vec::new();
        if let Some(root) = self.du_root.as_ref() {
            let mut node = root;
            for want in names {
                match node.children.iter().position(|c| &c.name == want) {
                    Some(i) => {
                        zoom.push(i);
                        node = &node.children[i];
                    }
                    None => break,
                }
            }
        }
        self.du_zoom = zoom;
    }

    /// The directory currently in view (root navigated by the `du_zoom` index path).
    fn du_view(&self) -> Option<&DuNode> {
        let mut node = self.du_root.as_ref()?;
        for &i in &self.du_zoom {
            node = node.children.get(i)?;
        }
        Some(node)
    }

    /// Recompute the current view's layout into the overlay rectangle — squarified boxes,
    /// or annulus sectors in rings mode. Called each frame the overlay is drawn, so it
    /// tracks window resizes, zoom changes and the mode toggle.
    fn du_relayout(&mut self, area: [f32; 4]) {
        // Read what the marker names *before* the sectors are dropped — `du_arcs` is the
        // only place that mapping exists, and the next line destroys it.
        let marked = self.du_mark_id(self.du_focus);
        let hovered = self.du_mark_id(self.du_hover);
        self.du_boxes.clear();
        self.du_arcs.clear();
        if self.du_rings {
            self.du_relayout_rings(area, marked, hovered);
            return;
        }
        // Snapshot the view's children (name, size) and total, then drop the borrow so the
        // boxes can be pushed into `self`.
        let (children, view_size): (Vec<(String, u64, String)>, u64) = match self.du_view() {
            Some(v) => (
                v.children
                    .iter()
                    .map(|c| (c.name.clone(), c.size_kb, c.path.clone()))
                    .collect(),
                v.size_kb,
            ),
            None => return,
        };
        let view_path = match self.du_view() {
            Some(v) => v.path.clone(),
            None => return,
        };
        let child_sum: u64 = children.iter().map(|(_, s, _)| s).sum();
        // Weights: each child (largest-first), then a "(files here)" remainder for the bytes
        // in this directory itself, so the boxes sum to the whole (spec §4).
        let mut weights: Vec<u64> = children.iter().map(|(_, s, _)| *s).collect();
        let remainder = view_size.saturating_sub(child_sum);
        if remainder > 0 && !children.is_empty() {
            weights.push(remainder);
        }
        let rects = squarify(&weights, area);
        for (i, r) in rects.iter().enumerate() {
            let (name, path, size_kb, child) = match children.get(i) {
                Some((n, s, p)) => (n.clone(), p.clone(), *s, Some(i)),
                None => ("(files here)".to_string(), view_path.clone(), remainder, None),
            };
            self.du_boxes.push(DuBox { rect: *r, name, path, size_kb, child });
        }
        // Re-point the keyboard marker at the cell it was on, by identity rather than by
        // position — the same hazard the rings have, for the same reason (see
        // `du_relayout_rings`). The pointer does not mark treemap cells, so only the focus
        // is carried across.
        self.du_focus = box_mark_find(&self.du_boxes, marked);
    }

    /// Lay the rings out in the largest circle the overlay rect holds (spec-du-rings.md §4).
    /// The hub is left empty for the view node's own label and the radius that remains
    /// splits evenly into one band per scanned depth, so every level gets equal thickness
    /// however deep the tree goes.
    fn du_relayout_rings(
        &mut self,
        area: [f32; 4],
        marked: Option<(String, bool)>,
        hovered: Option<(String, bool)>,
    ) {
        self.du_hub = None;
        let outer = 0.5 * area[2].min(area[3]) - 2.0;
        if outer < 24.0 {
            return; // no room to draw rings anyone could read
        }
        let center = [area[0] + 0.5 * area[2], area[1] + 0.5 * area[3]];
        let hub = (outer * 0.26).max(10.0);
        self.du_arcs = match self.du_view() {
            Some(v) => {
                // Only as many bands as this view has levels, so the rings always fill the
                // circle — however deep into the scan the zoom has gone.
                let levels = subtree_depth(v, DU_RING_DEPTH).max(1);
                sunburst(v, center, hub, (outer - hub) / levels as f32, levels)
            }
            None => return,
        };
        self.du_hub = Some((center, hub));
        // Re-point the marker at the sector it was on, by identity rather than by
        // position. `du_arcs` is rebuilt by every resize, zoom and — since the scan became
        // progressive — four times a second while it runs, and the index that named
        // `.config` one frame names `Documents` the next as sectors are inserted ahead of
        // it. Clearing only an out-of-range index does not catch that: the index stays
        // perfectly valid while quietly meaning something else, so the strip reads out a
        // directory the user never marked and `Enter` composes a `cd` to it.
        self.du_focus = self.du_mark_find(marked);
        self.du_hover = self.du_mark_find(hovered);
    }

    /// What the marker names, read against whichever layout is currently laid out. Both
    /// layouts answer with an identity string and a "is the remainder cell" flag; the
    /// strings are never compared across layouts, because switching layouts drops the
    /// marker (`t` clears it) and a relayout only ever rebuilds the one that is open.
    fn du_mark_id(&self, at: Option<usize>) -> Option<(String, bool)> {
        if self.du_rings {
            arc_mark_id(&self.du_arcs, at)
        } else {
            box_mark_id(&self.du_boxes, at)
        }
    }

    fn du_mark_find(&self, id: Option<(String, bool)>) -> Option<usize> {
        arc_mark_find(&self.du_arcs, id)
    }

    /// The sector under the pointer, innermost ring first. Sectors never overlap, so the
    /// first hit is the only hit; the order just makes the scan stop early near the hub.
    fn du_arc_at(&self, x: f32, y: f32) -> Option<usize> {
        self.du_arcs.iter().position(|a| arc_hit(a, x, y))
    }

    /// Track the sector under the pointer while the rings are open, so the strip can read
    /// out its full path and size. Redraws only when the sector actually changes.
    fn du_hover_at(&mut self, x: f32, y: f32) {
        let hit = self.du_arc_at(x, y);
        if hit != self.du_hover {
            self.du_hover = hit;
            // The pointer wins while it is over a sector: one marker, not two fighting.
            if hit.is_some() {
                self.du_focus = None;
            }
            self.request_redraw();
        }
    }

    fn du_key(&mut self, key: &Key) {
        match key {
            Key::Named(NamedKey::Escape) => self.du_close(),
            // `t` swaps the layout: rings show every scanned depth at once, the treemap
            // shows one level at a time with more room for labels.
            Key::Character(c) if c.eq_ignore_ascii_case("t") => {
                self.du_rings = !self.du_rings;
                self.du_hover = None;
                self.du_focus = None;
                self.request_redraw();
            }
            // Arrow keys walk the chart without a pointer — around and across the rings
            // (spec-du-rings.md §5), or cell to cell over the treemap
            // (spec-du-treemap.md §5).
            Key::Named(NamedKey::ArrowLeft) => self.du_arrow(DuDir::Left),
            Key::Named(NamedKey::ArrowRight) => self.du_arrow(DuDir::Right),
            Key::Named(NamedKey::ArrowUp) => self.du_arrow(DuDir::Up),
            Key::Named(NamedKey::ArrowDown) => self.du_arrow(DuDir::Down),
            // Space is the keyboard's click: zoom into whatever is focused. `Enter` keeps
            // its own meaning (compose a `cd`), so the two are never confused.
            Key::Named(NamedKey::Space) => self.du_zoom_focus(),
            Key::Named(NamedKey::Backspace) => {
                if self.du_zoom.pop().is_some() {
                    self.du_focus = None;
                    self.request_redraw();
                } else {
                    self.du_close();
                }
            }
            Key::Named(NamedKey::Enter) => self.du_cd(),
            _ => {}
        }
    }

    /// An arrow key while the overlay is open. The two layouts read the same four keys
    /// differently, because they have different axes: the rings have a ring and a depth
    /// (left/right go round, up/down go shallower/deeper), while the treemap is one level
    /// tiling a rectangle, where the keys mean only the four directions on screen.
    fn du_arrow(&mut self, dir: DuDir) {
        if self.du_rings {
            self.du_focus_step(match dir {
                DuDir::Left => DuStep::Prev,
                DuDir::Right => DuStep::Next,
                DuDir::Up => DuStep::In,
                DuDir::Down => DuStep::Out,
            });
        } else {
            self.du_focus_move(dir);
        }
    }

    /// Move the keyboard focus one treemap cell (spec-du-treemap.md §5). Treemap only —
    /// the rings go through [`Self::du_focus_step`], which has a depth axis to offer.
    fn du_focus_move(&mut self, dir: DuDir) {
        if self.du_rings || self.du_boxes.is_empty() {
            return;
        }
        // At the edge of the map, leave the focus where it is rather than dropping it: a
        // rectangle has nothing to wrap around, and silently unmarking would read as the
        // key having been missed. The rings' one exception — inward from the innermost
        // ring clears the mark, because the hub *is* the view itself — has no counterpart
        // here, where every cell sits at the same level. `Backspace` (up a level) is what
        // clears a treemap mark.
        if let Some(i) = rect_step(&self.du_boxes, self.du_focus, dir) {
            self.du_focus = Some(i);
            self.request_redraw();
        }
    }

    /// Move the keyboard focus one sector (spec-du-rings.md §5). Rings only — the treemap
    /// goes through [`Self::du_focus_move`], which steps by screen direction instead.
    fn du_focus_step(&mut self, step: DuStep) {
        if !self.du_rings || self.du_arcs.is_empty() {
            return;
        }
        // The pointer and the keyboard drive one focus between them: arrowing away from a
        // hovered sector continues from where the pointer left off, rather than jumping.
        let from = self.du_focus.or(self.du_hover);
        match arc_step(&self.du_arcs, from, step) {
            Some(i) => {
                self.du_focus = Some(i);
                self.du_hover = None;
            }
            // Inward from the innermost ring is the view itself: drop the focus so the
            // strip reads the whole directory again.
            None if step == DuStep::In => {
                self.du_focus = None;
                self.du_hover = None;
            }
            // Nowhere to go (outward from the last ring): leave the focus where it is
            // rather than silently losing it.
            None => return,
        }
        self.request_redraw();
    }

    /// `Space` — zoom into the focused cell, exactly as clicking it would. A ring sector
    /// carries its whole index path and so descends every level at once; a treemap cell is
    /// always one level down from the view, so it carries a single index.
    fn du_zoom_focus(&mut self) {
        let path = if self.du_rings {
            self.du_focus
                .or(self.du_hover)
                .and_then(|i| self.du_arcs.get(i))
                .and_then(|a| a.zoom.clone())
        } else {
            self.du_focus
                .and_then(|i| self.du_boxes.get(i))
                .and_then(|b| b.child)
                .map(|ci| vec![ci])
        };
        let Some(path) = path else {
            return;
        };
        self.du_zoom_into(path);
    }

    /// A left-click while the overlay is open: zoom into the clicked directory if it has
    /// children (spec §5). In rings mode a sector carries its whole index path, so a click
    /// on an outer ring descends every level at once rather than one at a time.
    fn du_click(&mut self, x: f32, y: f32) {
        if self.du_rings {
            if let Some(path) = self.du_arc_at(x, y).and_then(|i| self.du_arcs[i].zoom.clone()) {
                self.du_zoom_into(path);
            }
            return;
        }
        if let Some(b) = self.du_boxes.iter().find(|b| {
            x >= b.rect[0] && x < b.rect[0] + b.rect[2] && y >= b.rect[1] && y < b.rect[1] + b.rect[3]
        }) {
            if let Some(ci) = b.child {
                let has_children = self
                    .du_view()
                    .and_then(|v| v.children.get(ci))
                    .is_some_and(|c| !c.children.is_empty());
                if has_children {
                    self.du_zoom.push(ci);
                    self.request_redraw();
                }
            }
        }
    }

    /// Descend by a sector's whole index path — what a click and `Space` both do. A sector
    /// with no children of its own is not a destination: zooming there would show an empty
    /// circle, so the step is refused rather than taken.
    fn du_zoom_into(&mut self, path: Vec<usize>) {
        let mut node = self.du_view();
        for &i in &path {
            node = node.and_then(|n| n.children.get(i));
        }
        if node.is_some_and(|n| !n.children.is_empty()) {
            self.du_zoom.extend(path);
            self.du_hover = None;
            self.du_focus = None;
            self.request_redraw();
        }
    }

    /// `Enter` — compose `cd <path>` for the directory in view (spec §5, insert-never-run):
    /// relativised to the scan root, shell-quoted, with the typed line cleared first.
    fn du_cd(&mut self) {
        // A marked cell is what the strip is reading out, so that is the directory `Enter`
        // means — otherwise it is the view itself, as before.
        let marked = self
            .du_marked()
            .filter(|&(_, _, dir)| dir)
            .map(|(p, _, _)| p.to_string());
        let (root, path) = match (self.du_root.as_ref(), marked, self.du_view()) {
            (Some(r), Some(p), _) => (r.path.clone(), p),
            (Some(r), None, Some(v)) => (r.path.clone(), v.path.clone()),
            _ => return,
        };
        let arg = shell_quote(&relativize(&root, &path));
        self.pty_write(b"\x05\x15"); // clear the input line (see cd_choose)
        self.pty_write(format!("cd {arg} ").as_bytes());
        self.scroll(Scroll::Bottom);
        self.du_close();
    }

    /// Whatever the arrows or the pointer have marked, in whichever layout is open: its
    /// full path and size for the readout strip, and whether it is a directory `Enter` can
    /// `cd` to. `(files here)` is not one — it stands for its parent's own loose files, and
    /// carries that parent's path, so following it would mean cd-ing to a directory the
    /// user did not mark.
    fn du_marked(&self) -> Option<(&str, u64, bool)> {
        let at = self.du_focus.or(self.du_hover)?;
        if self.du_rings {
            let a = self.du_arcs.get(at)?;
            Some((&a.path, a.size_kb, a.zoom.is_some()))
        } else {
            let b = self.du_boxes.get(at)?;
            Some((&b.path, b.size_kb, b.child.is_some()))
        }
    }

    /// The breadcrumb / status strip above the chart: the current path and total size, the
    /// key hints, and — in rings mode, where sectors are too narrow to label — the full
    /// path and size of whatever the pointer is over. "du" alone while a message shows.
    fn du_title(&self) -> String {
        let Some(v) = self.du_view().filter(|_| self.du_msg.is_none()) else {
            return "du".to_string();
        };
        let mode = if self.du_rings { "t treemap" } else { "t rings" };
        // While the scan runs, say so and keep a count moving — the sizes on screen are
        // lower bounds until it stops, and a still picture would not admit that.
        let state = match (self.du_scanning, self.du_note.as_deref()) {
            (Some(n), _) => format!("scanning… {n} dirs · "),
            (None, Some(note)) => format!("partial — {note} · "),
            (None, None) => String::new(),
        };
        // Each layout names its own arrow keys, because they move along different axes.
        let keys = if self.du_rings {
            "←→ ring · ↑↓ depth · Space zoom · Backspace up · Enter cd"
        } else {
            "←→↑↓ move · Space zoom · Backspace up · Enter cd"
        };
        // Whatever is marked — by the pointer or by the arrows — is what the strip reads
        // out and what `Enter` acts on, so the two can never disagree.
        match self.du_marked() {
            Some((path, size_kb, _)) => format!(
                "du · {state}{} · {}   ·  {keys} · {mode} · Esc",
                path,
                fmt_kib(size_kb),
            ),
            None => format!(
                "du · {state}{} · {}   ·  {keys} · {mode} · Esc",
                v.path,
                fmt_kib(v.size_kb),
            ),
        }
    }

    /// Open the `free` memory gauge (spec-free-gauge.md): run a read-only `free -k`, parse
    /// it, and show RAM/swap as proportional segmented bars. Instant (reads /proc/meminfo),
    /// so no thread/timeout. Display-only — there is no command to compose.
    fn free_open(&mut self) {
        self.man_on = false;
        self.preview_on = false;
        self.ps_on = false;
        self.cd_on = false;
        self.du_on = false;
        self.free_on = true;
        let parsed = std::process::Command::new("free")
            .arg("-k")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| parse_free(&String::from_utf8_lossy(&o.stdout)));
        match parsed {
            Some(info) => {
                self.free_info = Some(info);
                self.free_msg = None;
            }
            None => {
                self.free_info = None;
                self.free_msg = Some("free unavailable or unparseable.".into());
            }
        }
        self.request_redraw();
    }

    fn free_close(&mut self) {
        self.free_on = false;
        self.free_info = None;
        self.free_msg = None;
        self.request_redraw();
    }

    fn free_key(&mut self, key: &Key) {
        // Read-only: Esc / Enter (or the toggle chord) all just dismiss it.
        if matches!(key, Key::Named(NamedKey::Escape) | Key::Named(NamedKey::Enter)) {
            self.free_close();
        }
    }

    /// Build the gauge panel's `(title, body, spans)`: a segmented RAM bar (used / buff-cache
    /// / free) with a legend, then a swap bar when swap exists. Colour is redundant with
    /// segment length (spec §4).
    fn free_render(&self, info: &FreeInfo) -> (String, String, Vec<BodySpan>) {
        let fg = self.theme.fg;
        let muted = blend(self.theme.bg, self.theme.fg, 0.55);
        let bar_w = (self.cols as usize).saturating_sub(8).clamp(16, 60);
        let mut spans: Vec<BodySpan> = Vec::new();
        // Bar segments are sized against the sum of the segments shown (so they always fill
        // the bar exactly — `free`'s used+cache+free can top 100% of total because procps
        // counts reclaimable slab in both used and buff/cache). Legend %s stay against total.
        let seg = |kb: u64, denom: u64| ((kb as f64 / denom.max(1) as f64) * bar_w as f64).round() as usize;
        let pct = |kb: u64, total: u64| (kb as f64 / total.max(1) as f64 * 100.0).round();

        // RAM bar: used | buff/cache | free.
        let m = &info.mem;
        let rsum = m.used_kb + m.buff_cache_kb + m.free_kb;
        let used = seg(m.used_kb, rsum);
        let cache = seg(m.buff_cache_kb, rsum);
        let free = bar_w.saturating_sub(used + cache);
        spans.push(("RAM  ".to_string(), fg, true, false));
        spans.push(("█".repeat(used), HEAT_RED, false, false));
        spans.push(("█".repeat(cache), HEAT_YELLOW, false, false));
        spans.push(("█".repeat(free), HEAT_GREEN, false, false));
        spans.push((
            format!(
                "\n     used {} ({:.0}%) · buff/cache {} ({:.0}%) · free {} ({:.0}%) · avail {} ({:.0}%)",
                fmt_kib(m.used_kb), pct(m.used_kb, m.total_kb),
                fmt_kib(m.buff_cache_kb), pct(m.buff_cache_kb, m.total_kb),
                fmt_kib(m.free_kb), pct(m.free_kb, m.total_kb),
                fmt_kib(m.available_kb), pct(m.available_kb, m.total_kb),
            ),
            muted, false, false,
        ));

        // Swap bar (only when swap exists): used | free.
        if let Some(s) = info.swap.filter(|s| s.total_kb > 0) {
            let su = seg(s.used_kb, s.total_kb);
            let sf = bar_w.saturating_sub(su);
            spans.push(("\nSwap ".to_string(), fg, true, false));
            spans.push(("█".repeat(su), HEAT_RED, false, false));
            spans.push(("█".repeat(sf), HEAT_GREEN, false, false));
            spans.push((
                format!(
                    "\n     used {} ({:.0}%) · free {} ({:.0}%)",
                    fmt_kib(s.used_kb), pct(s.used_kb, s.total_kb),
                    fmt_kib(s.free_kb), pct(s.free_kb, s.total_kb),
                ),
                muted, false, false,
            ));
        }
        let body: String = spans.iter().map(|(t, _, _, _)| t.as_str()).collect();
        let title = format!("free — {} RAM total   ·  Esc / Enter closes", fmt_kib(m.total_kb));
        (title, body, spans)
    }

    // --- uptime load gauge (spec-load-gauge.md) ------------------------------------------
    /// Open the load gauge: run a read-only `uptime` with **`LC_ALL=C`** (forced — some
    /// locales print the load averages with a decimal comma, which is unparseable), parse it,
    /// and attach the CPU core count so the bars scale to capacity. Instant; display-only.
    fn load_open(&mut self) {
        self.man_on = false;
        self.preview_on = false;
        self.ps_on = false;
        self.cd_on = false;
        self.du_on = false;
        self.free_on = false;
        self.df_on = false;
        self.ping_on = false;
        self.load_on = true;
        self.load_cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        let parsed = std::process::Command::new("uptime")
            .env("LC_ALL", "C")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| parse_uptime(&String::from_utf8_lossy(&o.stdout)));
        match parsed {
            Some(info) => {
                self.load_info = Some(info);
                self.load_msg = None;
            }
            None => {
                self.load_info = None;
                self.load_msg = Some("uptime unavailable or unparseable.".into());
            }
        }
        self.request_redraw();
    }

    fn load_close(&mut self) {
        self.load_on = false;
        self.load_info = None;
        self.load_msg = None;
        self.request_redraw();
    }

    fn load_key(&mut self, key: &Key) {
        // Read-only: Esc / Enter dismiss.
        if matches!(key, Key::Named(NamedKey::Escape) | Key::Named(NamedKey::Enter)) {
            self.load_close();
        }
    }

    /// Build the load gauge panel's `(title, body, spans)`: three horizontal bars (1 / 5 / 15
    /// min), each filled to `min(load / cores, 1)` and coloured by the load÷cores ratio, over
    /// a faint track. Colour is redundant with bar length (spec §4). Display-only.
    fn load_render(&self, info: &UptimeInfo) -> (String, String, Vec<BodySpan>) {
        let fg = self.theme.fg;
        let muted = blend(self.theme.bg, self.theme.fg, 0.55);
        let track = blend(self.theme.bg, self.theme.fg, 0.18);
        let bar_w = (self.cols as usize).saturating_sub(8).clamp(16, 60);
        let cores = self.load_cores.max(1);
        let rows = [("1 min ", info.load1), ("5 min ", info.load5), ("15 min", info.load15)];
        let mut spans: Vec<BodySpan> = Vec::new();
        for (i, (label, load)) in rows.iter().enumerate() {
            if i > 0 {
                spans.push(("\n".to_string(), fg, false, false));
            }
            let ratio = load / cores as f64;
            let fill = (ratio.min(1.0) * bar_w as f64).round() as usize;
            let empty = bar_w.saturating_sub(fill);
            spans.push((format!("{label} "), fg, true, false));
            spans.push(("█".repeat(fill), load_band(ratio), false, false));
            spans.push(("█".repeat(empty), track, false, false));
            spans.push((
                format!("  {load:.2}  ({:.0}% of {cores})", ratio * 100.0),
                muted,
                false,
                false,
            ));
        }
        // Subtitle: up <duration> · N users · M cores.
        let mut sub = String::new();
        if let Some(up) = &info.up {
            sub.push_str(&format!("up {up}"));
        }
        if let Some(users) = info.users {
            if !sub.is_empty() {
                sub.push_str(" · ");
            }
            sub.push_str(&format!("{users} user{}", if users == 1 { "" } else { "s" }));
        }
        if !sub.is_empty() {
            sub.push_str(" · ");
        }
        sub.push_str(&format!("{cores} core{}", if cores == 1 { "" } else { "s" }));
        let body: String = spans.iter().map(|(t, _, _, _)| t.as_str()).collect();
        let title = format!("load — {sub}   ·  Esc / Enter closes");
        (title, body, spans)
    }

    // --- netstat connections table (spec-netstat-table.md) -------------------------------
    /// Open the connections panel: run a **read-only** `ss -tunap` (ss is the data source —
    /// net-tools `netstat` is deprecated and drops the udp State column), parse the sockets,
    /// and show them as a state-coloured, listening-first table. Display-only — nothing runs.
    fn net_open(&mut self) {
        self.man_on = false;
        self.preview_on = false;
        self.ps_on = false;
        self.cd_on = false;
        self.du_on = false;
        self.free_on = false;
        self.df_on = false;
        self.ping_on = false;
        self.load_on = false;
        self.net_on = true;
        let parsed = std::process::Command::new("ss")
            .args(["-tunap"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| parse_ss(&String::from_utf8_lossy(&o.stdout)));
        match parsed {
            Some(conns) => {
                self.net_conns = Some(conns);
                self.net_msg = None;
            }
            None => {
                self.net_conns = None;
                self.net_msg = Some("ss unavailable or unparseable.".into());
            }
        }
        self.request_redraw();
    }

    fn net_close(&mut self) {
        self.net_on = false;
        self.net_conns = None;
        self.net_msg = None;
        self.request_redraw();
    }

    fn net_key(&mut self, key: &Key) {
        // Read-only: Esc / Enter dismiss.
        if matches!(key, Key::Named(NamedKey::Escape) | Key::Named(NamedKey::Enter)) {
            self.net_close();
        }
    }

    /// Build the connections panel's `(title, body, spans)`: an aligned table (proto · state ·
    /// local · peer · process), one row per socket **coloured by state** (spec §4), sorted
    /// **listening-first**, with a `sockets · listening · established` summary. Display-only.
    fn net_render(&self, conns: &[Conn]) -> (String, String, Vec<BodySpan>) {
        let muted = blend(self.theme.bg, self.theme.fg, 0.55);
        // Listening-first: LISTEN/UNCONN sort ahead, then stable by original order.
        let listening = |s: &str| {
            let u = s.to_ascii_uppercase();
            u == "LISTEN" || u == "UNCONN"
        };
        let mut rows: Vec<&Conn> = conns.iter().collect();
        rows.sort_by_key(|c| !listening(&c.state));
        // Column widths from the data (capped so a pathological address can't blow the layout).
        let w = |f: fn(&Conn) -> &str, cap: usize| {
            rows.iter().map(|c| f(c).chars().count()).max().unwrap_or(0).clamp(0, cap)
        };
        let wp = w(|c| c.proto.as_str(), 5).max(5);
        let ws = w(|c| c.state.as_str(), 10).max(6);
        let wl = w(|c| c.local.as_str(), 28).max(14);
        let wr = w(|c| c.peer.as_str(), 28).max(14);
        let clip = |s: &str, n: usize| -> String {
            let len = s.chars().count();
            if len <= n {
                format!("{s:<n$}")
            } else {
                let keep: String = s.chars().take(n.saturating_sub(1)).collect();
                format!("{keep}…")
            }
        };
        let mut spans: Vec<BodySpan> = Vec::new();
        // Header row (bold, muted).
        spans.push((
            format!(
                "{}  {}  {}  {}  {}\n",
                clip("PROTO", wp),
                clip("STATE", ws),
                clip("LOCAL ADDRESS", wl),
                clip("PEER ADDRESS", wr),
                "PROCESS"
            ),
            muted,
            true,
            false,
        ));
        let mut n_listen = 0usize;
        let mut n_estab = 0usize;
        for c in &rows {
            let su = c.state.to_ascii_uppercase();
            if listening(&c.state) {
                n_listen += 1;
            } else if su == "ESTAB" {
                n_estab += 1;
            }
            let color = net_state_color(&c.state, muted);
            let proc = c.process.as_deref().unwrap_or("");
            spans.push((
                format!(
                    "{}  {}  {}  {}  {}\n",
                    clip(&c.proto, wp),
                    clip(&c.state, ws),
                    clip(&c.local, wl),
                    clip(&c.peer, wr),
                    proc
                ),
                color,
                false,
                false,
            ));
        }
        let body: String = spans.iter().map(|(t, _, _, _)| t.as_str()).collect();
        let title = format!(
            "connections — {} sockets · {} listening · {} established   ·  Esc / Enter closes",
            rows.len(),
            n_listen,
            n_estab
        );
        (title, body, spans)
    }

    // --- git status preview (sampa-gitdec; porcelain v1) ---------------------------------
    /// Open the git-status panel: run a **read-only** `git -C <cwd> status --porcelain -b`
    /// (porcelain v1 is git's stable machine format) with `LC_ALL=C`, parse it, and show the
    /// changed paths grouped the way `git status` presents them. Display-only — nothing runs.
    fn git_open(&mut self) {
        self.man_on = false;
        self.preview_on = false;
        self.ps_on = false;
        self.cd_on = false;
        self.du_on = false;
        self.free_on = false;
        self.df_on = false;
        self.ping_on = false;
        self.load_on = false;
        self.net_on = false;
        self.git_on = true;
        let cwd = self.session_cwd().unwrap_or_else(|| ".".into());
        // A non-zero exit is how git reports "not a git repository" — treat it (and any
        // unparseable output) as a status line, never a crash.
        let parsed = std::process::Command::new("git")
            .args(["-C", &cwd, "status", "--porcelain", "-b"])
            .env("LC_ALL", "C")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| parse_status(&String::from_utf8_lossy(&o.stdout)));
        match parsed {
            Some(st) => {
                self.git_status = Some(st);
                self.git_msg = None;
            }
            None => {
                self.git_status = None;
                self.git_msg = Some("not a git repository (or git unavailable).".into());
            }
        }
        self.request_redraw();
    }

    fn git_close(&mut self) {
        self.git_on = false;
        self.git_status = None;
        self.git_msg = None;
        self.request_redraw();
    }

    fn git_key(&mut self, key: &Key) {
        // Read-only: Esc / Enter dismiss.
        if matches!(key, Key::Named(NamedKey::Escape) | Key::Named(NamedKey::Enter)) {
            self.git_close();
        }
    }

    /// Build the git-status panel's `(title, body, spans)`: the changed paths grouped as
    /// `git status` shows them — staged (green) / unstaged (amber) / untracked (grey) /
    /// conflicted (red) — each row `<label>: <path>` (renames carry `orig -> path`). A clean
    /// tree says so. Display-only — nothing is composed or run.
    fn git_render(&self, st: &GitStatus) -> (String, String, Vec<BodySpan>) {
        let muted = blend(self.theme.bg, self.theme.fg, 0.55);
        let mut spans: Vec<BodySpan> = Vec::new();
        let mut group = |title: &str, changes: &[Change], color: [u8; 3]| {
            if changes.is_empty() {
                return;
            }
            spans.push((format!("{} ({})\n", title, changes.len()), color, true, false));
            for c in changes {
                let path = match &c.orig {
                    Some(orig) => format!("{orig} -> {}", c.path),
                    None => c.path.clone(),
                };
                spans.push((format!("  {}: {}\n", c.label, path), color, false, false));
            }
        };
        group("Staged", &st.staged, HEAT_GREEN);
        group("Unstaged", &st.unstaged, HEAT_YELLOW);
        group("Untracked", &st.untracked, muted);
        group("Conflicted", &st.conflicted, HEAT_RED);
        if st.is_clean() {
            spans.push(("working tree clean\n".into(), HEAT_GREEN, false, false));
        }
        let body: String = spans.iter().map(|(t, _, _, _)| t.as_str()).collect();
        // Header: branch + upstream + divergence.
        let mut head = format!("git — {}", st.branch);
        if let Some(up) = &st.upstream {
            head.push_str(&format!(" → {up}"));
        }
        if st.ahead > 0 || st.behind > 0 {
            head.push_str(&format!(" (ahead {}, behind {})", st.ahead, st.behind));
        }
        if st.no_commits {
            head.push_str(" · no commits yet");
        }
        let title = format!("{head}   ·  Esc / Enter closes");
        (title, body, spans)
    }

    // --- df disk-free gauge (spec-df-gauge.md) -------------------------------------------
    /// Open the df gauge: kick a **timeout-bounded** `df -k` off-thread (it can block on a
    /// stale mount) and show a status line until `DfReady` lands. Display-only.
    fn df_open(&mut self) {
        self.man_on = false;
        self.preview_on = false;
        self.ps_on = false;
        self.cd_on = false;
        self.du_on = false;
        self.free_on = false;
        self.ping_on = false;
        self.df_on = true;
        self.df_rows = None;
        self.df_msg = Some("running df …".into());
        self.request_redraw();
        let gen = self.df_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let result = run_df();
            let _ = proxy.send_event(UserEvent::DfReady { gen, result });
        });
    }

    fn df_close(&mut self) {
        self.df_on = false;
        self.df_rows = None;
        self.df_msg = None;
        self.request_redraw();
    }

    /// Deliver a background `df` result, unless stale (gen bumped) or the overlay closed.
    fn df_ready(&mut self, gen: u64, result: Result<Vec<FsUsage>, String>) {
        if !self.df_on || gen != self.df_gen.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        match result {
            Ok(rows) => {
                self.df_rows = Some(rows);
                self.df_msg = None;
            }
            Err(e) => {
                self.df_rows = None;
                self.df_msg = Some(e);
            }
        }
        self.request_redraw();
    }

    fn df_key(&mut self, key: &Key) {
        // Read-only: Esc / Enter dismiss.
        if matches!(key, Key::Named(NamedKey::Escape) | Key::Named(NamedKey::Enter)) {
            self.df_close();
        }
    }

    /// Build the df gauge panel's `(title, body, spans)`: one segmented bar per filesystem
    /// (used / reserved / free), sorted fullest-first, the used slice coloured by a use% band.
    /// Colour is redundant with bar length (spec §4). Display-only.
    fn df_render(&self, rows: &[FsUsage]) -> (String, String, Vec<BodySpan>) {
        let fg = self.theme.fg;
        let muted = blend(self.theme.bg, self.theme.fg, 0.55);
        let dim = blend(self.theme.bg, self.theme.fg, 0.35);
        let bar_w = (self.cols as usize).saturating_sub(24).clamp(12, 48);
        // Use%-band colour: green < 70, yellow < 85, orange < 95, red ≥ 95.
        let band = |p: u32| -> [u8; 3] {
            if p >= 95 {
                HEAT_RED
            } else if p >= 85 {
                [0xd1, 0x9a, 0x66] // orange
            } else if p >= 70 {
                HEAT_YELLOW
            } else {
                HEAT_GREEN
            }
        };
        // Sort fullest-first without mutating the caller's slice (spec §4).
        let mut order: Vec<&FsUsage> = rows.iter().collect();
        order.sort_by_key(|f| std::cmp::Reverse(f.use_pct));

        let mut spans: Vec<BodySpan> = Vec::new();
        for (i, fs) in order.iter().enumerate() {
            if i > 0 {
                spans.push(("\n".to_string(), fg, false, false));
            }
            let size = fs.size_kb.max(1);
            // reserved = size − used − avail (root-only blocks); a dim slice when non-zero.
            let reserved_kb = fs.size_kb.saturating_sub(fs.used_kb + fs.avail_kb);
            let seg = |kb: u64| ((kb as f64 / size as f64) * bar_w as f64).round() as usize;
            let used = seg(fs.used_kb).min(bar_w);
            let resv = seg(reserved_kb).min(bar_w - used);
            let free = bar_w - used - resv;
            let label = trunc_tail(&fs.mount, 18);
            spans.push((format!("{label:<18} "), fg, true, false));
            spans.push(("█".repeat(used), band(fs.use_pct), false, false));
            spans.push(("█".repeat(resv), dim, false, false));
            spans.push(("█".repeat(free), HEAT_GREEN, false, false));
            spans.push((
                format!(
                    "\n{}{}% · {} / {} · {} free",
                    " ".repeat(19),
                    fs.use_pct,
                    fmt_kib(fs.used_kb),
                    fmt_kib(fs.size_kb),
                    fmt_kib(fs.avail_kb),
                ),
                muted,
                false,
                false,
            ));
        }
        let body: String = spans.iter().map(|(t, _, _, _)| t.as_str()).collect();
        let title = format!(
            "df — {} filesystem{}   ·  fullest first  ·  Esc / Enter closes",
            order.len(),
            if order.len() == 1 { "" } else { "s" },
        );
        (title, body, spans)
    }

    // --- ping latency chart (spec-ping-chart.md) -----------------------------------------
    /// Open the ping chart: take the host from the typed line (last non-flag token; a leading
    /// `-` is rejected) and run a **bounded** ping off-thread. Display-only.
    fn ping_open(&mut self) {
        self.man_on = false;
        self.preview_on = false;
        self.ps_on = false;
        self.cd_on = false;
        self.du_on = false;
        self.free_on = false;
        self.df_on = false;
        self.ping_on = true;
        self.ping_report = None;
        // Host = last non-flag token of the typed line (spec §3); a leading `-` can't be a host.
        let line = self.grid_command_line();
        let host = line
            .split_whitespace()
            .skip(1)
            .filter(|t| !t.starts_with('-'))
            .last()
            .map(|s| s.to_string());
        let Some(host) = host else {
            self.ping_msg = Some("ping needs a host — type e.g. `ping example.com`.".into());
            self.request_redraw();
            return;
        };
        self.ping_msg = Some(format!("pinging {host} …"));
        self.request_redraw();
        let gen = self.ping_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let result = run_ping(&host);
            let _ = proxy.send_event(UserEvent::PingReady { gen, result });
        });
    }

    fn ping_close(&mut self) {
        self.ping_on = false;
        self.ping_report = None;
        self.ping_msg = None;
        self.request_redraw();
    }

    /// Deliver a background `ping` result, unless stale (gen bumped) or the overlay closed.
    fn ping_ready(&mut self, gen: u64, result: Result<PingReport, String>) {
        if !self.ping_on || gen != self.ping_gen.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        match result {
            Ok(rep) => {
                self.ping_report = Some(rep);
                self.ping_msg = None;
            }
            Err(e) => {
                self.ping_report = None;
                self.ping_msg = Some(e);
            }
        }
        self.request_redraw();
    }

    fn ping_key(&mut self, key: &Key) {
        // Read-only: Esc / Enter dismiss.
        if matches!(key, Key::Named(NamedKey::Escape) | Key::Named(NamedKey::Enter)) {
            self.ping_close();
        }
    }

    /// Build the ping chart panel's `(title, body, spans)`: a per-packet latency **sparkline**
    /// (one block glyph per sequence, height ∝ RTT, coloured by a latency band), a red floor
    /// tick for a lost packet, then a summary. Colour is redundant with height (spec §4).
    fn ping_render(&self, rep: &PingReport) -> (String, String, Vec<BodySpan>) {
        let fg = self.theme.fg;
        let muted = blend(self.theme.bg, self.theme.fg, 0.55);
        const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        // Latency band: green < 30 ms, yellow < 100, orange < 200, red ≥ 200.
        let band = |ms: f64| -> [u8; 3] {
            if ms >= 200.0 {
                HEAT_RED
            } else if ms >= 100.0 {
                [0xd1, 0x9a, 0x66] // orange
            } else if ms >= 30.0 {
                HEAT_YELLOW
            } else {
                HEAT_GREEN
            }
        };
        let by_seq: std::collections::HashMap<u32, f64> =
            rep.replies.iter().map(|r| (r.seq, r.time_ms)).collect();
        let max_seq = rep
            .replies
            .iter()
            .map(|r| r.seq)
            .max()
            .unwrap_or(0)
            .max(rep.transmitted);
        let peak = rep.replies.iter().map(|r| r.time_ms).fold(0.0_f64, f64::max);
        // Scale divisor is floored at 1 ms so sub-millisecond noise (e.g. localhost) doesn't
        // fill the bars; the displayed `peak` stays the true max so it matches the summary.
        let scale = peak.max(1.0);

        let mut spans: Vec<BodySpan> = Vec::new();
        spans.push(("RTT  ".to_string(), fg, true, false));
        for seq in 1..=max_seq {
            match by_seq.get(&seq) {
                Some(&ms) => {
                    let lvl = ((ms / scale) * 7.0).round().clamp(0.0, 7.0) as usize;
                    spans.push((BLOCKS[lvl].to_string(), band(ms), false, false));
                }
                // Missing sequence = packet loss → a red floor tick, so loss is visible in place.
                None => spans.push(("▁".to_string(), HEAT_RED, false, false)),
            }
        }
        spans.push((format!("   peak {:.1} ms", peak), muted, false, false));

        let host = rep
            .host
            .clone()
            .or_else(|| rep.ip.clone())
            .unwrap_or_else(|| "?".into());
        let mut summary = format!(
            "\n{} · {}/{} received · {:.0}% loss",
            host, rep.received, rep.transmitted, rep.loss_pct,
        );
        if let Some(rtt) = &rep.rtt {
            summary.push_str(&format!(
                "\navg {:.1} ms · min {:.1} · max {:.1} · mdev {:.1}",
                rtt.avg, rtt.min, rtt.max, rtt.mdev,
            ));
        }
        spans.push((summary, muted, false, false));
        let body: String = spans.iter().map(|(t, _, _, _)| t.as_str()).collect();
        let title = format!("ping {host}   ·  Esc / Enter closes");
        (title, body, spans)
    }

    /// Toggle the live command-preview panel; enabling it previews the current line.
    fn preview_toggle(&mut self) {
        self.preview_on = !self.preview_on;
        if self.preview_on {
            self.preview_text.clear();
            self.preview_line.clear();
            self.schedule_preview();
        }
        self.request_redraw();
    }

    /// The session shell's current working directory, so a preview's `ls`/`cat`, the `du`
    /// scan and the `cd` picker reflect what the user sees. Under tmux that is the attached
    /// pane's directory, not the tmux client's (see [`Self::cwd_for`]).
    fn session_cwd(&self) -> Option<String> {
        let pane = self.tmux_pane();
        self.cwd_for(pane.as_ref())
    }

    /// [`Self::session_cwd`] for a caller that already asked tmux: the pane's directory when
    /// there is one, else `/proc/<pid>/cwd` of sampa's child — which, under tmux, is only
    /// where tmux happened to be started.
    fn cwd_for(&self, pane: Option<&TmuxPane>) -> Option<String> {
        if let Some(p) = pane.filter(|p| !p.cwd.is_empty()) {
            return Some(p.cwd.clone());
        }
        let pid = self.pty.lock().ok()?.pid()?;
        std::fs::read_link(format!("/proc/{pid}/cwd"))
            .ok()?
            .to_str()
            .map(str::to_string)
    }

    /// The tmux pane in front of the user, when tmux is the foreground program on this
    /// session's pty (see [`tmux_pane_of`]). `None` — after two `/proc` reads — otherwise.
    fn tmux_pane(&self) -> Option<TmuxPane> {
        let pid = self.pty.lock().ok()?.pid()?;
        tmux_pane_of(pid)
    }

    /// Schedule a debounced preview of the current line. After the debounce, only the
    /// newest request (matching `preview_gen`) runs `run_preview` off-thread; the gate
    /// in `sampa-preview` refuses anything that could write. No-op when the panel is off.
    fn schedule_preview(&mut self) {
        if !self.preview_on {
            return;
        }
        let gen = self
            .preview_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let gen_arc = std::sync::Arc::clone(&self.preview_gen);
        let proxy = self.proxy.clone();
        // Asked once, here on the UI thread: it gives both the directory and where in the
        // grid the pane's prompt is.
        let pane = self.tmux_pane();
        let cwd = self.cwd_for(pane.as_ref());
        let state = std::sync::Arc::clone(&self.state);
        let theme = self.theme;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(PREVIEW_DEBOUNCE_MS));
            // Superseded by newer input → don't even run the (possibly costly) command.
            if gen_arc.load(std::sync::atomic::Ordering::SeqCst) != gen {
                return;
            }
            // Read the command straight off the grid — now that the shell's echo (and any
            // completion / autosuggestion redraw) has settled — rather than reconstructing
            // it from keystrokes. This is what makes paste, history recall, and accepted
            // autosuggestions preview correctly.
            // cursor_on=true so the snapshot carries the cursor position (cursor_rc). Read
            // the command via OSC 133 command-start when available, else the heuristic.
            let line = state
                .lock()
                .ok()
                .map(|g| prompt_command(&g.term, &theme, g.cmd_start, pane.as_ref()))
                .unwrap_or_default();
            if line.is_empty() {
                // Clears the panel back to idle (e.g. an empty prompt after Enter).
                let _ = proxy.send_event(UserEvent::PreviewReady {
                    gen, line, ran: false, text: String::new(),
                });
                return;
            }
            let (ran, text) = match sampa_preview::run_preview(&line, cwd.as_deref()) {
                sampa_preview::Preview::Ran(out) => (true, out),
                sampa_preview::Preview::NotRun(reason) => (false, reason),
            };
            let _ = proxy.send_event(UserEvent::PreviewReady { gen, line, ran, text });
        });
    }

    /// The command at the prompt right now, read from the grid (see [`command_from_grid`]).
    /// Synchronous — used by the man panel, which fires on a keypress when the grid is
    /// already current (no pending echo).
    fn grid_command_line(&self) -> String {
        // Ask tmux before taking the grid lock: the query spawns a process, and the pty
        // reader needs that lock to keep draining output meanwhile.
        let pane = self.tmux_pane();
        let Ok(g) = self.state.lock() else {
            return String::new();
        };
        prompt_command(&g.term, &self.theme, g.cmd_start, pane.as_ref())
    }

    /// Accept a completed preview if it's still the newest and the panel is open.
    fn preview_ready(&mut self, gen: u64, line: String, ran: bool, text: String) {
        if !self.preview_on
            || gen != self.preview_gen.load(std::sync::atomic::Ordering::SeqCst)
        {
            return; // stale or panel closed
        }
        self.preview_line = line;
        self.preview_ran = ran;
        self.preview_text = text;
        self.preview_scroll = 0; // new output → back to the top
        self.request_redraw();
    }

    /// Scroll the preview panel's output by `delta` lines (mouse wheel); the render clamps the
    /// window to what fits, so we only bound it to the last line here.
    fn preview_scroll_by(&mut self, delta: usize, down: bool) {
        let max = self.preview_text.lines().count().saturating_sub(1);
        self.preview_scroll = scroll_offset(self.preview_scroll, delta, down, max);
        self.request_redraw();
    }

    /// The preview panel's header text (command + verdict).
    fn preview_status(&self) -> String {
        if self.preview_line.is_empty() {
            "preview — type a read-only command".to_string()
        } else if self.preview_ran {
            format!("preview ✓ {}", self.preview_line)
        } else {
            let base = format!("preview ✗ {} — {}", self.preview_line, self.preview_text);
            // Not a dead end when the command has a richer view: name the chord that opens
            // it (live binding, so a rebind shows here too).
            let chord = self.keys.chord_str(Action::EnhancePs);
            match enhance_view_for(first_command_token(&self.preview_line)) {
                // An unbound enhance action has no chord to name — stay silent rather
                // than point at a key that does nothing.
                Some(view) if !chord.is_empty() => {
                    format!("{base}  ·  {} opens the {view}", prettify_chord(chord))
                }
                _ => base,
            }
        }
    }

    /// Apply VT-raised side effects on the main thread (§13): route query replies to
    /// the PTY, sanitize + set the window title, and gate OSC-52 clipboard writes.
    fn drain_app_events(&mut self) {
        // Drain every tab's UI events (title updates per-tab; window title tracks the
        // active one). Collect first to avoid borrow conflicts with self.clipboard.
        let mut retitle = false;
        let mut bell = false;
        let mut stores: Vec<String> = Vec::new();
        let mut ask: Option<String> = None;
        for i in 0..self.sessions.len() {
            while let Ok(ev) = self.sessions[i].app_rx.try_recv() {
                match ev {
                    AppEvent::Title(s) => {
                        self.sessions[i].title = sanitize_title(&s);
                        retitle |= i == self.active;
                    }
                    // OSC-52 write gate (§13). `allow` (or a session grant) writes straight
                    // through; `deny` drops silently; `ask` (the default) holds the payload
                    // for a consent modal — the latest pending write wins.
                    AppEvent::ClipboardStore(s) => {
                        if self.osc52_policy == Osc52Policy::Allow || self.osc52_session_allow {
                            stores.push(s);
                        } else if self.osc52_policy == Osc52Policy::Ask {
                            ask = Some(s);
                        }
                    }
                    AppEvent::Bell => bell |= i == self.active,
                }
            }
        }
        if let Some(text) = ask {
            self.osc52_prompt = Some(text);
            self.request_redraw();
        }
        if bell {
            self.bell_until = Some(std::time::Instant::now() + BELL_FLASH);
            self.request_redraw();
        }
        if let Some(clip) = self.clipboard.as_mut() {
            for s in stores {
                let _ = clip.set_text(s);
            }
        }
        if retitle {
            self.update_title();
        }
    }

    /// Key handling for the OSC-52 consent modal: Enter/`y` allow once, `a` allow for the
    /// session, Esc/`n` deny. Any other key is ignored (modal stays up).
    fn osc52_key(&mut self, key: &Key) {
        match key {
            Key::Named(NamedKey::Enter) => self.osc52_resolve(true, false),
            Key::Named(NamedKey::Escape) => self.osc52_resolve(false, false),
            Key::Character(c) if c.eq_ignore_ascii_case("y") => self.osc52_resolve(true, false),
            Key::Character(c) if c.eq_ignore_ascii_case("a") => self.osc52_resolve(true, true),
            Key::Character(c) if c.eq_ignore_ascii_case("n") => self.osc52_resolve(false, false),
            _ => {}
        }
    }

    /// Resolve the pending OSC-52 write: on `allow`, write the payload to the system
    /// clipboard; `for_session` also grants every later write this session (no more prompts).
    /// On deny, the payload is dropped. Either way the modal closes.
    fn osc52_resolve(&mut self, allow: bool, for_session: bool) {
        let pending = self.osc52_prompt.take();
        if for_session {
            self.osc52_session_allow = true;
        }
        if allow {
            if let (Some(text), Some(clip)) = (pending, self.clipboard.as_mut()) {
                let _ = clip.set_text(text);
            }
        }
        self.request_redraw();
    }

    /// Scroll the primary-screen scrollback (no-op on the alt screen), then repaint.
    fn scroll(&mut self, s: Scroll) {
        let mut changed = false;
        if let Ok(mut g) = self.state.lock() {
            if !g.term.mode().contains(TermMode::ALT_SCREEN) {
                g.term.scroll_display(s);
                changed = true;
            }
        }
        if changed {
            self.request_redraw();
        }
    }

    /// Live config reload: re-read the file and re-apply theme + font (colors, family,
    /// size). Scrollback size stays as at launch (needs a fresh Term).
    fn reload_config(&mut self) {
        let cfg = load_config();
        self.theme = theme_from(&cfg.colors);
        self.font_size = cfg.font.size.clamp(6.0, 72.0);
        self.font_size_base = self.font_size; // zoom resets to the configured size
        self.keys = Keybindings::load_and_report(); // pick up any [keybindings] changes
        self.ligatures = cfg.font.ligatures;
        self.font_family = primary_family(&cfg.font.family);
        self.cursor_style = cfg.cursor.style;
        self.blink = cfg.cursor.blink;
        self.badges_on = load_folder_badges();
        if !self.blink {
            self.cursor_on = true;
        }
        if std::env::var_os("SAMPA_DEBUG").is_some() {
            eprintln!(
                "config reloaded: size={} family={:?} bg={:?}",
                self.font_size, self.font_family, self.theme.bg
            );
        }
        // Re-load the palette into the VT color table.
        if let Ok(mut g) = self.state.lock() {
            let g = &mut *g;
            g.parser.advance(&mut g.term, &color_setup(&cfg.colors));
        }
        if let Some(gfx) = &mut self.gfx {
            gfx.r.apply_config(
                self.theme,
                self.font_size,
                self.font_family.clone(),
                self.cursor_style,
                self.ligatures,
            );
        }
        // New cell metrics → recompute grid geometry and resize the term/PTY.
        if let Some(size) = self.window.as_ref().map(|w| w.inner_size()) {
            self.resize(size.width.max(1), size.height.max(1));
        }
        self.request_redraw();
    }

    /// Change the font size by `delta` points (Ctrl +/−), clamped, then re-lay the grid.
    fn zoom_by(&mut self, delta: f32) {
        self.apply_font_size((self.font_size + delta).clamp(FONT_SIZE_MIN, FONT_SIZE_MAX));
    }

    /// Restore the configured font size (Ctrl+0).
    fn zoom_reset(&mut self) {
        self.apply_font_size(self.font_size_base);
    }

    /// Apply a new font size: rebuild the renderer's metrics and reflow the grid/PTY.
    fn apply_font_size(&mut self, size: f32) {
        if (size - self.font_size).abs() < f32::EPSILON {
            return;
        }
        self.font_size = size;
        if let Some(gfx) = &mut self.gfx {
            gfx.r.apply_config(self.theme, self.font_size, self.font_family.clone(), self.cursor_style, self.ligatures);
        }
        if let Some(sz) = self.window.as_ref().map(|w| w.inner_size()) {
            self.resize(sz.width.max(1), sz.height.max(1));
        }
        self.request_redraw();
    }

    fn render_now(&mut self) {
        // One snapshot per split pane (usually just one). The focused pane also gets the
        // in-place ps colouring and search highlight overlays. `panes` is cloned so the
        // per-pane `&mut self` (apply_*) calls don't collide with iterating it.
        let panes = self.layout.leaves();
        let focus = self.focus.min(panes.len().saturating_sub(1));
        let mut pane_snaps: Vec<Snapshot> = Vec::with_capacity(panes.len());
        for (pi, &si) in panes.iter().enumerate() {
            let focused = pi == focus;
            let built = self.sessions.get(si).and_then(|s| {
                s.state.lock().ok().map(|g| {
                    let snap = build_snapshot(&g.term, &self.theme, cursor_style_of(&g.term), self.cursor_on && focused);
                    (snap, if self.badges_on { file_links(&g.term) } else { Vec::new() })
                })
            });
            let Some((mut s, links)) = built else { continue };
            s.badges = links
                .into_iter()
                .filter_map(|(r, c, uri)| self.badges.lookup(&uri).map(|b| (r, c, b)))
                .collect();
            if focused {
                self.apply_ps_inplace(&mut s);
                self.apply_search_highlight(&mut s);
            }
            pane_snaps.push(s);
        }
        if pane_snaps.is_empty() {
            return;
        }
        let fidx = focus.min(pane_snaps.len() - 1);
        let snap = &pane_snaps[fidx]; // focused pane — for the dump + IME anchor below
        // Treemap relayout up front (it borrows `self` mutably), cloned into owned locals so
        // the later view builders — palette/ai/panel, which borrow `self` — don't collide.
        let du_boxes_local: Vec<DuBox>;
        let du_arcs_local: Vec<DuArc>;
        let du_hub_local: Option<([f32; 2], f32, String)>;
        let du_title_local: String;
        let du_msg_local: Option<String>;
        if self.du_on {
            let (win_w, win_h) = self
                .window
                .as_ref()
                .map(|w| (w.inner_size().width as f32, w.inner_size().height as f32))
                .unwrap_or((0.0, 0.0));
            let top = top_offset(self.sessions.len());
            let lh = self.cell_metrics().1;
            let area = [
                PAD,
                top + PAD + lh, // leave a row at the top for the breadcrumb strip
                (win_w - 2.0 * PAD).max(1.0),
                (win_h - top - 2.0 * PAD - lh).max(1.0),
            ];
            self.du_relayout(area);
            du_boxes_local = self.du_boxes.clone();
            du_arcs_local = self.du_arcs.clone();
            // The hub label names the directory the rings describe — the one `Enter` cds to.
            du_hub_local = self.du_hub.zip(self.du_view()).map(|((c, r), v)| {
                (c, r, format!("{}\n{}", v.name, fmt_kib(v.size_kb)))
            });
            du_title_local = self.du_title();
            du_msg_local = self.du_msg.clone();
        } else {
            du_boxes_local = Vec::new();
            du_arcs_local = Vec::new();
            du_hub_local = None;
            du_title_local = String::new();
            du_msg_local = None;
        }
        if !self.dumped && std::env::var_os("SAMPA_DUMP_GRID").is_some() {
            let text = snap.to_text();
            if text.contains("SEAM_OK") {
                self.dumped = true;
                eprintln!("---GRID DUMP (PTY->VT->render path)---");
                for line in text.lines().filter(|l| !l.trim().is_empty()) {
                    eprintln!("| {}", line.trim_end());
                }
                eprintln!("---END GRID DUMP---");
            }
        }
        let tabs: Vec<String> = self.sessions.iter().map(|s| s.title.clone()).collect();
        let active = self.active;
        let search = self.search_on.then(|| self.search_bar_text());
        // Window the filtered command list around the selection for the dropdown.
        let (pal_rows, pal_sel): (Vec<PaletteMatch>, usize) = if self.palette_on {
            let start = palette_window(self.palette_idx, self.palette_filtered.len(), PALETTE_VISIBLE);
            let rows = self.palette_filtered.iter().skip(start).take(PALETTE_VISIBLE).cloned().collect();
            (rows, self.palette_idx - start)
        } else {
            (Vec::new(), 0)
        };
        let palette = self.palette_on.then(|| PaletteView {
            query: &self.palette_query,
            rows: &pal_rows,
            selected: pal_sel,
        });
        // Bottom panel: the man page (modal) or, if not, the live command preview.
        // Both slice their body to the lines that fit the window.
        let panel_title;
        let panel_body;
        let man_spans: Vec<BodySpan>;
        let ps_title;
        let ps_body;
        let ps_spans: Vec<BodySpan>;
        let cd_title;
        let cd_body;
        let cd_spans: Vec<BodySpan>;
        let free_title;
        let free_body;
        let free_spans: Vec<BodySpan>;
        let df_title;
        let df_body;
        let df_spans: Vec<BodySpan>;
        let ping_title;
        let ping_body;
        let ping_spans: Vec<BodySpan>;
        let load_title;
        let load_body;
        let load_spans: Vec<BodySpan>;
        let net_title;
        let net_body;
        let net_spans: Vec<BodySpan>;
        let git_title;
        let git_body;
        let git_spans: Vec<BodySpan>;
        let ai_title;
        let ai_body_spans: Vec<BodySpan>;
        let (_, lh) = self.cell_metrics();
        let win_h = self.window.as_ref().map(|w| w.inner_size().height as f32).unwrap_or(0.0);
        let ptop = top_offset(self.sessions.len());
        let fit = |max: usize| {
            let avail = (win_h - ptop - (lh + 6.0) - 6.0).max(lh);
            ((avail / lh).floor() as usize).clamp(1, max)
        };
        // The AI suggester is a centered floating card (its own render channel), not a
        // bottom band: an accent header + a rich body (command highlighted, 'c' copies).
        let ai = if let Some(text) = &self.osc52_prompt {
            // OSC-52 consent modal: reuses the centered-card path. Priority over the AI card
            // (only one is ever built) — matches the key-routing precedence above.
            let fg = self.theme.fg;
            let muted = blend(self.theme.bg, self.theme.fg, 0.55);
            let accent = self.theme.cursor;
            let (label, preview) = osc52_preview(text);
            ai_title = "Clipboard write requested".to_string();
            ai_body_spans = vec![
                (
                    format!("An application wants to copy {label} to the system clipboard (OSC 52)."),
                    fg,
                    false,
                    false,
                ),
                ("\n\n".to_string(), muted, false, false),
                (preview, accent, false, false),
                (
                    "\n\nEnter / y  allow once  ·  a  allow this session  ·  Esc / n  deny".to_string(),
                    muted,
                    false,
                    false,
                ),
            ];
            Some(AiCard { title: &ai_title, body_spans: &ai_body_spans })
        } else if let Some(uri) = &self.link_confirm {
            // Link-open confirm modal: shows the real target before opening (the visible
            // OSC-8 text can differ from the URI). Reuses the centered-card path.
            let fg = self.theme.fg;
            let muted = blend(self.theme.bg, self.theme.fg, 0.55);
            let accent = self.theme.cursor;
            ai_title = "Open link?".to_string();
            ai_body_spans = vec![
                ("This will open in your browser:".to_string(), fg, false, false),
                ("\n\n".to_string(), muted, false, false),
                (uri.clone(), accent, false, true),
                (
                    "\n\nEnter / o  open  ·  Esc / n  cancel".to_string(),
                    muted,
                    false,
                    false,
                ),
            ];
            Some(AiCard { title: &ai_title, body_spans: &ai_body_spans })
        } else if let Some(text) = &self.paste_confirm {
            // Multi-line paste confirm: the app isn't in bracketed-paste mode, so these lines
            // would run on paste. Show how many and a preview before committing (§13).
            let fg = self.theme.fg;
            let muted = blend(self.theme.bg, self.theme.fg, 0.55);
            let accent = self.theme.cursor;
            let (n, preview) = paste_preview(text);
            ai_title = "Run pasted text?".to_string();
            ai_body_spans = vec![
                (
                    format!("This paste is {n} lines with no bracketed-paste guard — pressing Enter runs them:"),
                    fg,
                    false,
                    false,
                ),
                ("\n\n".to_string(), muted, false, false),
                (preview, accent, false, true),
                (
                    "\n\nEnter / y  paste & run  ·  Esc / n  cancel".to_string(),
                    muted,
                    false,
                    false,
                ),
            ];
            Some(AiCard { title: &ai_title, body_spans: &ai_body_spans })
        } else if self.ai_on {
            let accent = self.theme.cursor;
            let fg = self.theme.fg;
            let muted = blend(self.theme.bg, self.theme.fg, 0.55);
            const WARN: [u8; 3] = [0xe0, 0x6c, 0x75];
            let mut spans: Vec<BodySpan> = Vec::new();
            match &self.ai_state {
                AiState::Editing => {
                    ai_title = "Ask AI".to_string();
                    spans.push((format!("▸ {}\u{2588}", self.ai_query), fg, false, false));
                    spans.push((
                        "\n\nEnter sends your text to the Claude API · Esc cancels".into(),
                        muted, false, false,
                    ));
                }
                AiState::Pending => {
                    ai_title = "Ask AI".to_string();
                    spans.push((format!("▸ {}", self.ai_query), muted, false, false));
                    spans.push(("\n\nContacting the Claude API…".into(), fg, false, true));
                }
                AiState::Result { command, explanation } => {
                    ai_title = "Ask AI — suggestion".to_string();
                    spans.push((explanation.clone(), fg, false, true));
                    spans.push(("\n\n$ ".into(), muted, false, false));
                    spans.push((command.clone(), accent, true, false));
                    spans.push((
                        "\n\nEnter inserts it at the prompt (never runs it) · c copies · Esc".into(),
                        muted, false, false,
                    ));
                }
                AiState::Explanation { command, text } => {
                    ai_title = "Explain".to_string();
                    spans.push(("$ ".into(), muted, false, false));
                    spans.push((command.clone(), accent, true, false));
                    spans.push((format!("\n\n{text}"), fg, false, false));
                    spans.push(("\n\nc copies · Esc closes".into(), muted, false, false));
                }
                AiState::UrlPreview { url, text } => {
                    ai_title = "URL preview".to_string();
                    spans.push(("🔗 ".into(), muted, false, false));
                    spans.push((url.clone(), accent, true, false));
                    spans.push((format!("\n\n{text}"), fg, false, false));
                    spans.push(("\n\nc copies · Esc closes".into(), muted, false, false));
                }
                AiState::Error(e) => {
                    ai_title = "Ask AI — error".to_string();
                    spans.push((e.clone(), WARN, false, false));
                    spans.push(("\n\nEdit and press Enter to retry · Esc cancels".into(), muted, false, false));
                }
            }
            ai_body_spans = spans;
            Some(AiCard { title: &ai_title, body_spans: &ai_body_spans })
        } else {
            None
        };
        let panel = if self.man_on {
            let visible = fit(MAN_VISIBLE);
            let total = self.man_lines.len();
            let start = self.man_scroll.min(total.saturating_sub(1));
            let end = (start + visible).min(total);
            let vis = self.man_lines.get(start..end).unwrap_or(&[]);
            panel_body = vis.join("\n");
            // In-panel search: colour the matching lines in the visible window (body_spans must
            // concatenate back to `panel_body`, so a `\n` span sits between each line).
            let matches = man_matches(&self.man_lines, &self.man_query);
            let body_spans = if self.man_query.is_empty() {
                None
            } else {
                let hit = self.theme.cursor;
                let fg = self.theme.fg;
                let mut spans: Vec<BodySpan> = Vec::with_capacity(vis.len() * 2);
                for (i, line) in vis.iter().enumerate() {
                    let is_hit = matches.binary_search(&(start + i)).is_ok();
                    spans.push((line.clone(), if is_hit { hit } else { fg }, is_hit, false));
                    if i + 1 < vis.len() {
                        spans.push(("\n".to_string(), fg, false, false));
                    }
                }
                man_spans = spans;
                Some(man_spans.as_slice())
            };
            // gh/cargo/npm/docker/kubectl/helm/aws (and their `<sub>` drill-ins) show a cheat-sheet, not a man page.
            let is_cheatsheet = |c: &str| {
                let prog = c.split_whitespace().next().unwrap_or("");
                matches!(prog, "gh" | "cargo" | "npm" | "docker" | "kubectl" | "helm" | "aws")
            };
            let label = if is_cheatsheet(&self.man_cmd) {
                format!("{} — commands", self.man_cmd)
            } else {
                format!("man {}", self.man_cmd)
            };
            let pos = if total > 0 { format!("{}–{}/{}", start + 1, end, total) } else { "0/0".into() };
            panel_title = if self.man_loading {
                format!("{label} — loading…")
            } else if self.man_searching {
                format!("{label}   /{}▏   {} matches   ·  Enter jump · Esc", self.man_query, matches.len())
            } else if !self.man_query.is_empty() {
                format!("{label}   {pos}   /{} ({} matches)   ·  n/N · / · Esc", self.man_query, matches.len())
            } else {
                format!("{label}   {pos}   ·  ↑/↓ PgUp/PgDn · / search · Esc")
            };
            Some(PanelView { title: &panel_title, body: &panel_body, body_spans })
        } else if self.preview_on {
            let visible = fit(PREVIEW_VISIBLE);
            // The body is the command output (only when it actually ran); a rejection's
            // reason lives in the header instead. The mouse wheel scrolls a long output.
            let src = if self.preview_ran { self.preview_text.as_str() } else { "" };
            let lines: Vec<&str> = src.lines().collect();
            let total = lines.len();
            let start = self.preview_scroll.min(total.saturating_sub(1));
            let end = (start + visible).min(total);
            panel_body = lines.get(start..end).map(|s| s.join("\n")).unwrap_or_default();
            // Show the scroll position + a wheel hint only when the output overflows.
            let pos = if total > visible {
                format!("  {}–{}/{} · wheel scrolls", start + 1, end, total)
            } else {
                String::new()
            };
            panel_title = format!("{}{}   ·  Ctrl+Shift+E hides", self.preview_status(), pos);
            Some(PanelView { title: &panel_title, body: &panel_body, body_spans: None })
        } else if self.ps_on {
            match self.ps_view.as_ref() {
                Some(PsView::Table(q)) => {
                    let (t, b, spans) = self.ps_render(q, fit(PS_VISIBLE));
                    ps_title = t;
                    ps_body = b;
                    ps_spans = spans;
                    Some(PanelView { title: &ps_title, body: &ps_body, body_spans: Some(&ps_spans) })
                }
                Some(PsView::Message(m)) => {
                    ps_title = "ps enhancement   ·  Esc".to_string();
                    ps_body = m.clone();
                    Some(PanelView { title: &ps_title, body: &ps_body, body_spans: None })
                }
                None => None,
            }
        } else if self.cd_on {
            let (t, b, spans) = self.cd_render(fit(PS_VISIBLE));
            cd_title = t;
            cd_body = b;
            cd_spans = spans;
            Some(PanelView { title: &cd_title, body: &cd_body, body_spans: Some(&cd_spans) })
        } else if self.free_on {
            match self.free_info.as_ref() {
                Some(info) => {
                    let (t, b, spans) = self.free_render(info);
                    free_title = t;
                    free_body = b;
                    free_spans = spans;
                    Some(PanelView { title: &free_title, body: &free_body, body_spans: Some(&free_spans) })
                }
                None => {
                    free_title = "free — memory   ·  Esc".to_string();
                    free_body = self.free_msg.clone().unwrap_or_default();
                    Some(PanelView { title: &free_title, body: &free_body, body_spans: None })
                }
            }
        } else if self.df_on {
            match self.df_rows.as_ref() {
                Some(rows) => {
                    let (t, b, spans) = self.df_render(rows);
                    df_title = t;
                    df_body = b;
                    df_spans = spans;
                    Some(PanelView { title: &df_title, body: &df_body, body_spans: Some(&df_spans) })
                }
                None => {
                    df_title = "df — disk free   ·  Esc".to_string();
                    df_body = self.df_msg.clone().unwrap_or_default();
                    Some(PanelView { title: &df_title, body: &df_body, body_spans: None })
                }
            }
        } else if self.ping_on {
            match self.ping_report.as_ref() {
                Some(rep) => {
                    let (t, b, spans) = self.ping_render(rep);
                    ping_title = t;
                    ping_body = b;
                    ping_spans = spans;
                    Some(PanelView { title: &ping_title, body: &ping_body, body_spans: Some(&ping_spans) })
                }
                None => {
                    ping_title = "ping — latency   ·  Esc".to_string();
                    ping_body = self.ping_msg.clone().unwrap_or_default();
                    Some(PanelView { title: &ping_title, body: &ping_body, body_spans: None })
                }
            }
        } else if self.load_on {
            match self.load_info.as_ref() {
                Some(info) => {
                    let (t, b, spans) = self.load_render(info);
                    load_title = t;
                    load_body = b;
                    load_spans = spans;
                    Some(PanelView { title: &load_title, body: &load_body, body_spans: Some(&load_spans) })
                }
                None => {
                    load_title = "load — uptime   ·  Esc".to_string();
                    load_body = self.load_msg.clone().unwrap_or_default();
                    Some(PanelView { title: &load_title, body: &load_body, body_spans: None })
                }
            }
        } else if self.net_on {
            match self.net_conns.as_ref() {
                Some(conns) => {
                    let (t, b, spans) = self.net_render(conns);
                    net_title = t;
                    net_body = b;
                    net_spans = spans;
                    Some(PanelView { title: &net_title, body: &net_body, body_spans: Some(&net_spans) })
                }
                None => {
                    net_title = "connections — ss   ·  Esc".to_string();
                    net_body = self.net_msg.clone().unwrap_or_default();
                    Some(PanelView { title: &net_title, body: &net_body, body_spans: None })
                }
            }
        } else if self.git_on {
            match self.git_status.as_ref() {
                Some(st) => {
                    let (t, b, spans) = self.git_render(st);
                    git_title = t;
                    git_body = b;
                    git_spans = spans;
                    Some(PanelView { title: &git_title, body: &git_body, body_spans: Some(&git_spans) })
                }
                None => {
                    git_title = "git status   ·  Esc".to_string();
                    git_body = self.git_msg.clone().unwrap_or_default();
                    Some(PanelView { title: &git_title, body: &git_body, body_spans: None })
                }
            }
        } else {
            None
        };
        // Help overlay: rebuilt each frame it's open (spec §5), so a config reload shows.
        let help = self.help_on.then(|| self.keys.help_rows());
        // IME preedit: the in-progress composition, drawn at the cursor cell.
        let preedit = (!self.preedit.is_empty())
            .then_some(())
            .and(snap.cursor_rc)
            .map(|(r, c)| {
                let caret = preedit_caret_cells(&self.preedit, self.preedit_cursor);
                (self.preedit.as_str(), r, c, caret)
            });
        // Keep the IME candidate window near the cursor while composing.
        if let (Some(w), Some((r, c))) = (&self.window, preedit.map(|(_, r, c, _)| (r, c))) {
            let (cw, lh) = self.cell_metrics();
            let top = top_offset(self.sessions.len());
            let (x, y) = (PAD + c as f32 * cw, top + r as f32 * lh);
            w.set_ime_cursor_area(PhysicalPosition::new(x, y), PhysicalSize::new(cw * 8.0, lh));
        }
        // Build the treemap view from the owned locals computed at the top (no `self` borrow).
        let du = self.du_on.then(|| DuView {
            boxes: &du_boxes_local,
            arcs: &du_arcs_local,
            rings: self.du_rings,
            hover: self.du_focus.or(self.du_hover),
            hub: du_hub_local.as_ref(),
            title: &du_title_local,
            msg: du_msg_local.as_deref(),
        });
        // Visual bell: flash a border while `bell_until` is in the future, re-drawing
        // until it lapses (then one final frame clears it).
        let bell = self.bell_until.is_some_and(|t| std::time::Instant::now() < t);
        // Transient corner message (failed/empty paste, and whatever else wants one later):
        // drawn only while it is live, dropped below once it lapses.
        let now = std::time::Instant::now();
        let toast = self
            .toast
            .as_ref()
            .filter(|t| t.visible_at(now))
            .map(|t| ToastView { text: &t.text, level: t.level });
        // Lay the panes out from the split tree: each leaf gets an absolute pixel rect (single
        // pane → the whole grid region). The rects are parallel to `pane_snaps` (both in leaf
        // traversal order). Dividers are the strips between siblings, drawn as thin rules.
        let (win_w, win_h) = self
            .window
            .as_ref()
            .map(|win| (win.inner_size().width as f32, win.inner_size().height as f32))
            .unwrap_or((0.0, 0.0));
        let rects = self.pane_rects(win_w, win_h);
        let divider_rects: Vec<[f32; 4]> =
            self.dividers(win_w, win_h).iter().map(|d| [d.rect.x, d.rect.y, d.rect.w, d.rect.h]).collect();
        let pane_views: Vec<PaneRender> = pane_snaps
            .iter()
            .enumerate()
            .map(|(pi, s)| {
                let rc = rects.get(pi).copied().unwrap_or(PaneRect { x: 0.0, y: 0.0, w: win_w, h: win_h });
                PaneRender {
                    snap: s,
                    x: rc.x,
                    y: rc.y,
                    w: rc.w,
                    h: rc.h,
                    focused: pi == fidx,
                    // The hover highlight belongs to the focused pane the mouse reads from.
                    hovered_link: if pi == fidx { self.hovered_link } else { None },
                }
            })
            .collect();
        // Screenshot-analysis (spec-window-analysis): if a capture is armed, grab this
        // frame to a PNG off the same GPU. Captured WITHOUT the AI card (it's showing
        // "Analyzing…") so the shot is the terminal as it was. Taken out before the &mut
        // self.gfx borrow so we can spawn the call (which touches self) afterwards.
        let pending = self.pending_analyze.take();
        let mut captured_png: Option<Vec<u8>> = None;
        if let Some(gfx) = &mut self.gfx {
            gfx.render(&pane_views, &divider_rects, &tabs, active, search.as_deref(), palette.as_ref(), panel.as_ref(), help.as_deref(), ai.as_ref(), du.as_ref(), preedit, bell, toast.as_ref());
            if pending.is_some() {
                captured_png = gfx.paint_to_png(&pane_views, &divider_rects, &tabs, active, search.as_deref(), palette.as_ref(), panel.as_ref(), help.as_deref(), du.as_ref(), preedit, bell);
            }
        }
        if let Some(pa) = pending {
            match captured_png {
                Some(png) => self.spawn_analyze(pa, png),
                None => {
                    self.ai_state = AiState::Error("Could not capture the window.".into());
                    self.request_redraw();
                }
            }
        }
        if bell {
            self.request_redraw();
        }
        // Drop a lapsed toast once its last frame is behind us (this frame already left it out).
        if self.toast.as_ref().is_some_and(|t| !t.visible_at(now)) {
            self.toast = None;
        }
        self.update_a11y();
    }

    /// Push the current terminal text to the accessibility tree — but only if a client
    /// (screen reader) is active, so it costs nothing otherwise. The closure captures
    /// owned data (not `self`) to keep clear of the `a11y` borrow.
    fn update_a11y(&mut self) {
        let Some(adapter) = self.a11y.as_mut() else {
            return;
        };
        let title = self
            .sessions
            .get(self.active)
            .map(|s| s.title.clone())
            .unwrap_or_else(|| self.title.clone());
        let state = Arc::clone(&self.state);
        let cursor_style = self.cursor_style;
        adapter.update_if_active(|| {
            let text = state
                .lock()
                .ok()
                .map(|g| build_snapshot(&g.term, &Theme::default(), cursor_style, false).to_text())
                .unwrap_or_default();
            a11y_tree(&title, &text)
        });
    }

}

/// Encode a key press into the bytes a terminal application expects (§8.1).
///
/// Honors application-cursor mode (DECCKM) for the arrow/Home/End keys and encodes
/// modifiers with the xterm `CSI 1 ; <mod> <final>` / `CSI <code> ; <mod> ~` scheme
/// (mod = 1 + shift + 2·alt + 4·ctrl). Alt acts as Meta (ESC prefix). Kitty keyboard
/// protocol and IME/compose remain future work.
/// DECPAM (application keypad) escape for a numeric-keypad key, or `None` if it isn't one we
/// map. Under DECKPAM (`ESC =`) the keypad sends SS3 codes (`ESC O p`..`y` for 0–9, plus the
/// operators and keypad Enter) instead of digits, so an app can tell numpad from the main row.
fn app_keypad_code(key: &Key) -> Option<Vec<u8>> {
    let fin = match key {
        Key::Named(NamedKey::Enter) => 'M',
        Key::Character(c) => match c.as_str() {
            "0" => 'p', "1" => 'q', "2" => 'r', "3" => 's', "4" => 't',
            "5" => 'u', "6" => 'v', "7" => 'w', "8" => 'x', "9" => 'y',
            "*" => 'j', "+" => 'k', "," => 'l', "-" => 'm', "." => 'n', "/" => 'o',
            "=" => 'X',
            _ => return None,
        },
        _ => return None,
    };
    Some(format!("\x1bO{fin}").into_bytes())
}

/// XTFOCUS report for a focus change (DECSET 1004): `CSI I` on focus-in, `CSI O` on focus-out.
fn focus_report(focused: bool) -> &'static [u8] {
    if focused {
        b"\x1b[I"
    } else {
        b"\x1b[O"
    }
}

/// Seed a `Term`'s `default_cursor_style` from our config cursor style + blink. `Term::cursor_style()`
/// returns this until an app overrides it with **DECSCUSR** (`CSI Ps SP q`), so the config default
/// is honoured and the app's runtime choice wins — e.g. vim's bar cursor in insert mode.
fn seed_cursor_style(style: CursorStyle, blink: bool) -> alacritty_terminal::vte::ansi::CursorStyle {
    let shape = match style {
        CursorStyle::Block => CursorShape::Block,
        CursorStyle::Underline => CursorShape::Underline,
        CursorStyle::Bar => CursorShape::Beam,
    };
    alacritty_terminal::vte::ansi::CursorStyle { shape, blinking: blink }
}

/// The effective render cursor style for a term: its **live** shape (DECSCUSR, else our seeded
/// config default), mapped to the render enum. `Hidden`/`HollowBlock` fall back to `Block`
/// (visibility is handled separately, via `cursor_on` and the `Hidden` check in build_snapshot).
fn cursor_style_of<L: EventListener>(term: &Term<L>) -> CursorStyle {
    match term.cursor_style().shape {
        CursorShape::Underline => CursorStyle::Underline,
        CursorShape::Beam => CursorStyle::Bar,
        _ => CursorStyle::Block,
    }
}

#[allow(clippy::too_many_arguments)] // a cohesive key→bytes encoder: key + text + mode flags
fn encode_key(
    key: &Key,
    text: Option<&str>,
    shift: bool,
    alt: bool,
    ctrl: bool,
    app_cursor: bool,
    app_keypad: bool,
    numpad: bool,
    event: u8,
) -> Vec<u8> {
    let modn: u8 = 1 + shift as u8 + 2 * alt as u8 + 4 * ctrl as u8;
    // Kitty event-type suffix for the functional-key forms: `:event` on a repeat/release
    // (event != 1) also forces the full `CSI 1 ; modn …` form. Press (`1`) leaves the legacy
    // encoding byte-for-byte unchanged.
    let ev = if event != 1 { format!(":{event}") } else { String::new() };
    let force = event != 1;

    // Application keypad (DECKPAM): a numpad key sends its SS3 code, before any other mapping.
    if app_keypad && numpad {
        if let Some(bytes) = app_keypad_code(key) {
            return bytes;
        }
    }

    // Cursor keys: CSI form with a modifier, else SS3 under DECCKM, else CSI.
    let cursor = |fin: char| -> Vec<u8> {
        if modn > 1 || force {
            format!("\x1b[1;{modn}{ev}{fin}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{fin}").into_bytes()
        } else {
            format!("\x1b[{fin}").into_bytes()
        }
    };
    // Editing/function keys using the numeric "~" scheme.
    let tilde = |code: u8| -> Vec<u8> {
        if modn > 1 || force {
            format!("\x1b[{code};{modn}{ev}~").into_bytes()
        } else {
            format!("\x1b[{code}~").into_bytes()
        }
    };
    // F1–F4: SS3 form, or CSI with a modifier.
    let ss3 = |fin: char| -> Vec<u8> {
        if modn > 1 || force {
            format!("\x1b[1;{modn}{ev}{fin}").into_bytes()
        } else {
            format!("\x1bO{fin}").into_bytes()
        }
    };
    // Alt = Meta: prefix with ESC.
    let meta = |bytes: &[u8]| -> Vec<u8> {
        if alt {
            let mut v = Vec::with_capacity(bytes.len() + 1);
            v.push(0x1b);
            v.extend_from_slice(bytes);
            v
        } else {
            bytes.to_vec()
        }
    };

    match key {
        Key::Named(n) => match n {
            NamedKey::Enter => meta(b"\r"),
            NamedKey::Tab if shift => b"\x1b[Z".to_vec(), // CBT (back-tab)
            NamedKey::Tab => meta(b"\t"),
            NamedKey::Backspace => meta(&[0x7f]),
            NamedKey::Escape => meta(&[0x1b]),
            NamedKey::Space if ctrl => vec![0], // Ctrl-Space → NUL
            NamedKey::Space => meta(b" "),
            NamedKey::ArrowUp => cursor('A'),
            NamedKey::ArrowDown => cursor('B'),
            NamedKey::ArrowRight => cursor('C'),
            NamedKey::ArrowLeft => cursor('D'),
            NamedKey::Home => cursor('H'),
            NamedKey::End => cursor('F'),
            NamedKey::Insert => tilde(2),
            NamedKey::Delete => tilde(3),
            NamedKey::PageUp => tilde(5),
            NamedKey::PageDown => tilde(6),
            NamedKey::F1 => ss3('P'),
            NamedKey::F2 => ss3('Q'),
            NamedKey::F3 => ss3('R'),
            NamedKey::F4 => ss3('S'),
            NamedKey::F5 => tilde(15),
            NamedKey::F6 => tilde(17),
            NamedKey::F7 => tilde(18),
            NamedKey::F8 => tilde(19),
            NamedKey::F9 => tilde(20),
            NamedKey::F10 => tilde(21),
            NamedKey::F11 => tilde(23),
            NamedKey::F12 => tilde(24),
            _ => text.map(|t| meta(t.as_bytes())).unwrap_or_default(),
        },
        Key::Character(s) if ctrl => {
            let cb = ctrl_byte(s);
            if alt && !cb.is_empty() {
                let mut v = vec![0x1b];
                v.extend_from_slice(&cb);
                v
            } else {
                cb
            }
        }
        Key::Character(s) => meta(s.as_bytes()),
        _ => text.map(|t| meta(t.as_bytes())).unwrap_or_default(),
    }
}

/// Kitty keyboard modifier bitfield value (`1 + Σbits`): shift 1, alt 2, ctrl 4, super 8 — as
/// sent in the `CSI unicode ; modifiers u` form. `1` means no modifiers.
fn kitty_mods(shift: bool, alt: bool, ctrl: bool, superk: bool) -> u32 {
    1 + shift as u32 + 2 * alt as u32 + 4 * ctrl as u32 + 8 * superk as u32
}

/// Encode a key press under the **kitty keyboard protocol**, *disambiguate* level (`CSI > 1 u`).
/// Only the cases the legacy encoding renders ambiguously switch to the unambiguous
/// `CSI <codepoint> [; <mods>] u` form:
/// - **Esc** always (bare `ESC` collides with escape sequences) → `CSI 27 u`;
/// - a **text key with Ctrl/Alt/Super** → `CSI <base-codepoint> ; <mods> u` (so Ctrl+I is
///   distinct from Tab, Ctrl+M from Enter, and Alt+key isn't an ESC-prefixed byte);
/// - **Enter / Tab / Backspace / Space with a modifier** → their `CSI u` codepoints.
///
/// Everything else — plain typing, and the functional keys (arrows / F-keys / Home…PageDown,
/// whose legacy `CSI …` forms already carry the modifier) — defers to [`encode_key`], which is
/// already conformant. Higher levels (event types, report-all-as-esc, associated text) layer on
/// top via `event`, `report_all` and `assoc_text`.
///
/// `event` is the kitty event type: `1` press (the default), `2` repeat, or `3` release. A
/// **repeat** (event-types level, only when the app enabled event types) is encoded exactly like
/// its press but with the `:2` sub-parameter — so a plain text key still sends its text, while an
/// escape-form key (report-all, modified, functional) carries `:2` (e.g. `CSI <code>;<mods>:2 u`,
/// with associated text as `CSI <code>;<mods>:2;<text> u`). On **release** there is no text, so
/// *every* key is reported in its escape form with `:3`.
#[allow(clippy::too_many_arguments)]
fn encode_key_kitty(
    key: &Key,
    text: Option<&str>,
    shift: bool,
    alt: bool,
    ctrl: bool,
    superk: bool,
    app_cursor: bool,
    app_keypad: bool,
    numpad: bool,
    event: u8,
    report_all: bool,
    assoc_text: bool,
) -> Vec<u8> {
    let mods = kitty_mods(shift, alt, ctrl, superk);
    // Associated text (report-associated-text level, `CSI > 16 u`): when the key produces
    // insertable text, append it as a third field `CSI <code>;<mods>;<text> u` so an app in
    // report-all mode still learns what was typed. Only for text-producing presses — a release
    // carries no text, and ctrl/alt/super produce a control action, not text — so plain keys
    // and Shift-modified keys qualify but nothing else. Text is the produced codepoints (the
    // shifted result), joined by `:`; the code stays the base-layout key.
    let text_field: Option<String> = (assoc_text
        && event != 3
        && !(ctrl || alt || superk))
    .then_some(text)
    .flatten()
    .filter(|t| !t.is_empty() && t.chars().all(|c| c >= ' ' && c != '\u{7f}'))
    .map(|t| {
        t.chars()
            .map(|c| (c as u32).to_string())
            .collect::<Vec<_>>()
            .join(":")
    });
    // `CSI <code> [; <mods>[:event]] u`; the event sub-parameter forces the modifier field.
    // With associated text the modifier field is always present as a placeholder (empty = the
    // default of 1) so the text field lands in the third position.
    let csi_u = |cp: u32| -> Vec<u8> {
        if let Some(tf) = &text_field {
            if event != 1 {
                // The `:event` sub-parameter needs a modifier value before it, so it is written
                // explicitly (`1:2`) rather than left empty (matching kitty's repeat encoding).
                format!("\x1b[{cp};{mods}:{event};{tf}u").into_bytes()
            } else {
                // A plain press omits the default modifier value: `CSI <code>;;<text> u`.
                let modf = if mods > 1 { mods.to_string() } else { String::new() };
                format!("\x1b[{cp};{modf};{tf}u").into_bytes()
            }
        } else if event != 1 {
            format!("\x1b[{cp};{mods}:{event}u").into_bytes()
        } else if mods > 1 {
            format!("\x1b[{cp};{mods}u").into_bytes()
        } else {
            format!("\x1b[{cp}u").into_bytes()
        }
    };
    let legacy = || encode_key(key, text, shift, alt, ctrl, app_cursor, app_keypad, numpad, event);
    // A release reports every key (there is no text); `report_all` (report-all-keys-as-esc)
    // likewise makes even plain presses escapes. Otherwise the disambiguate rules apply — plain
    // typing stays text, only the ambiguous keys become CSI u.
    let esc = event == 3 || report_all;
    let modified = mods > 1;
    match key {
        Key::Named(NamedKey::Escape) => csi_u(27),
        Key::Named(NamedKey::Enter) if modified || esc => csi_u(13),
        Key::Named(NamedKey::Tab) if modified || esc => csi_u(9),
        Key::Named(NamedKey::Backspace) if modified || esc => csi_u(127),
        Key::Named(NamedKey::Space) if ctrl || alt || superk || esc => csi_u(32),
        Key::Character(s) if ctrl || alt || superk || esc => match s.chars().next() {
            // Base-layout codepoint: the logical char, ASCII-lowercased (Shift lives in `mods`).
            Some(c) => csi_u(u32::from(c.to_ascii_lowercase())),
            None => legacy(),
        },
        _ => legacy(),
    }
}

/// Map a character under Ctrl to its C0 control byte; empty if it has no mapping.
fn ctrl_byte(s: &str) -> Vec<u8> {
    let Some(c) = s.chars().next() else {
        return vec![];
    };
    let byte = match c {
        ' ' | '@' | '2' => 0,
        'a'..='z' => c as u8 - b'a' + 1,
        'A'..='Z' => c as u8 - b'A' + 1,
        '[' | '3' => 27,
        '\\' | '4' => 28,
        ']' | '5' => 29,
        '^' | '6' => 30,
        '_' | '7' => 31,
        '?' | '8' => 127,
        _ => return s.as_bytes().to_vec(), // no control code; pass through
    };
    vec![byte]
}

/// Encode a mouse event for an app that enabled mouse reporting (§8.2). Prefers SGR
/// 1006 (`CSI < b ; x ; y M/m`, no column limit) and falls back to legacy X10.
/// `col`/`row` are 0-based; returns `None` when no mouse mode is active.
fn mouse_report(
    mode: TermMode,
    cb_base: u8,
    col: usize,
    row: usize,
    pressed: bool,
    motion: bool,
    shift: bool,
    alt: bool,
    ctrl: bool,
) -> Option<Vec<u8>> {
    if !mode.intersects(TermMode::MOUSE_MODE) {
        return None;
    }
    let mut cb = cb_base;
    if motion {
        cb += 32;
    }
    if shift {
        cb += 4;
    }
    if alt {
        cb += 8;
    }
    if ctrl {
        cb += 16;
    }
    let (x, y) = (col + 1, row + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        Some(format!("\x1b[<{cb};{x};{y}{}", if pressed { 'M' } else { 'm' }).into_bytes())
    } else {
        // X10: release is button 3; coordinates are byte-offset by 32 (capped).
        let cbx = if pressed { cb } else { (cb & !3) | 3 };
        let e = |v: usize| (32 + v.min(223)) as u8;
        Some(vec![0x1b, b'[', b'M', 32 + cbx, e(x), e(y)])
    }
}

/// Extract the visible grid + attributes + cursor into a `Snapshot`. A **block** cursor
/// inverts its cell here; **bar/underline** cursors are recorded in `cursor` for the
/// renderer to draw a thin quad (and `cursor_on` lets blink hide it).
fn build_snapshot<L: EventListener>(
    term: &Term<L>,
    theme: &Theme,
    cursor_style: CursorStyle,
    cursor_on: bool,
) -> Snapshot {
    let content = term.renderable_content();
    let colors = content.colors;
    let cursor = content.cursor;
    let selection = content.selection;
    let grid = term.grid();
    let rows = grid.screen_lines();
    let cols = grid.columns();

    // Absolute-line coordinates: 0.. is the active screen, negatives are scrollback.
    // Display row r shows absolute line `r - display_offset`.
    let offset = grid.display_offset() as i32;
    let visible = cursor_on && !matches!(cursor.shape, CursorShape::Hidden);
    let cursor_abs = visible.then_some((cursor.point.line.0, cursor.point.column.0));
    let block = matches!(cursor_style, CursorStyle::Block);

    let mut cells = Vec::with_capacity(rows * cols);
    let mut cursor_cell = None;
    let mut cursor_rc = None;
    for r in 0..rows {
        let abs = r as i32 - offset;
        for c in 0..cols {
            let is_cursor = cursor_abs == Some((abs, c));
            if is_cursor {
                cursor_rc = Some((r, c)); // any style — used to anchor the IME preedit
            }
            if is_cursor && !block {
                cursor_cell = Some((r, c)); // bar/underline: drawn by the renderer
            }
            let selected = selection
                .as_ref()
                .is_some_and(|range| in_selection(range, abs, c));
            cells.push(cell_vis(
                &grid[Line(abs)][Column(c)],
                colors,
                is_cursor && block, // only the block cursor inverts the cell
                selected,
                theme.selection,
            ));
        }
    }
    Snapshot { cols, rows, offset, cells, cursor: cursor_cell, cursor_rc, cursor_style, history: grid.history_size(), badges: Vec::new() }
}

/// The `file:` links on screen, as `(row, badge column, uri)`: one per name `ls --hyperlink`
/// printed that has a blank cell after it to put a badge in.
fn file_links<L: EventListener>(term: &Term<L>) -> Vec<(usize, usize, String)> {
    let grid = term.grid();
    let (cols, offset) = (grid.columns(), grid.display_offset() as i32);
    let mut out = Vec::new();
    for r in 0..grid.screen_lines() {
        let row = &grid[Line(r as i32 - offset)];
        let mut c = 0;
        while c < cols {
            let Some(link) = row[Column(c)].hyperlink().filter(|h| is_file_uri(h.uri())) else {
                c += 1;
                continue;
            };
            while c < cols && row[Column(c)].hyperlink().is_some_and(|h| h.uri() == link.uri()) {
                c += 1;
            }
            // An erased cell can hold `\0`; it is as blank as a space.
            let after = (c..cols).map(|i| match row[Column(i)].c {
                '\0' | '\t' => ' ',
                ch => ch,
            });
            if let Some(off) = badge_offset(after) {
                out.push((r, c + off, link.uri().to_string()));
            }
        }
    }
    out
}

/// AccessKit node ids: a `Window` root containing one `Terminal` node whose value is
/// the visible grid text (so a screen reader can read it).
const A11Y_ROOT: AccessNodeId = AccessNodeId(0);
const A11Y_TERMINAL: AccessNodeId = AccessNodeId(1);

/// Build the accessibility tree: a window root labeled with the title, and a terminal
/// child whose value is `text` (the visible grid). Rebuilt on each update so the value
/// tracks the screen. Pure — unit-tested independently of the platform adapter.
fn a11y_tree(title: &str, text: &str) -> TreeUpdate {
    let mut root = AccessNode::new(AccessRole::Window);
    root.set_label(title);
    root.set_children(vec![A11Y_TERMINAL]);
    let mut term = AccessNode::new(AccessRole::Terminal);
    term.set_value(text);
    TreeUpdate {
        nodes: vec![(A11Y_ROOT, root), (A11Y_TERMINAL, term)],
        tree: Some(AccessTree::new(A11Y_ROOT)),
        focus: A11Y_TERMINAL,
    }
}

/// Whether grid cell (line, col) falls inside a selection range.
fn in_selection(range: &SelectionRange, line: i32, col: usize) -> bool {
    let (sl, sc) = (range.start.line.0, range.start.column.0);
    let (el, ec) = (range.end.line.0, range.end.column.0);
    if range.is_block {
        line >= sl && line <= el && col >= sc.min(ec) && col <= sc.max(ec)
    } else {
        (line > sl || (line == sl && col >= sc)) && (line < el || (line == el && col <= ec))
    }
}

/// Multi-click window for word/line selection.
const MULTI_CLICK_MS: u128 = 400;

/// Advance the click counter: a rapid click on the same cell counts up (capped at 3,
/// then wraps to 1); anything else restarts at 1.
fn next_click_count(prev: u8, same_cell: bool, elapsed_ms: u128) -> u8 {
    if same_cell && elapsed_ms < MULTI_CLICK_MS && (1..3).contains(&prev) {
        prev + 1
    } else {
        1
    }
}

/// New scroll offset after moving `delta` lines in a scrollable bottom panel: `down` grows
/// toward `max` (the last line), up shrinks toward 0. Pure, so the clamping is unit-tested.
fn scroll_offset(cur: usize, delta: usize, down: bool, max: usize) -> usize {
    if down {
        (cur + delta).min(max)
    } else {
        cur.saturating_sub(delta)
    }
}

/// Line indices in `lines` that contain `query`, case-insensitively (the man/cheat-sheet
/// in-panel search). An empty query matches nothing. Pure, so the search is unit-tested.
fn man_matches(lines: &[String], query: &str) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }
    let q = query.to_lowercase();
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.to_lowercase().contains(&q))
        .map(|(i, _)| i)
        .collect()
}

/// The next match strictly after `from` (`forward`) or before it, wrapping around the ends;
/// `None` when there are no matches. Drives `n`/`N` off the current scroll position.
fn man_next_match(matches: &[usize], from: usize, forward: bool) -> Option<usize> {
    if forward {
        matches.iter().find(|&&m| m > from).copied().or_else(|| matches.first().copied())
    } else {
        matches.iter().rev().find(|&&m| m < from).copied().or_else(|| matches.last().copied())
    }
}

/// Selection granularity for a click count: 1 = char, 2 = word, 3 = line.
fn selection_type_for(count: u8) -> SelectionType {
    match count {
        2 => SelectionType::Semantic,
        3 => SelectionType::Lines,
        _ => SelectionType::Simple,
    }
}

/// Selection type at drag start: a held modifier makes it a **block** (rectangular / column)
/// selection — copying the cells inside the rectangle, not the reading-order run — overriding
/// the click-count granularity. Otherwise the usual char/word/line by click count.
fn selection_type_for_click(count: u8, block: bool) -> SelectionType {
    if block {
        SelectionType::Block
    } else {
        selection_type_for(count)
    }
}

/// Resolve one grid cell (color + attributes + cursor inversion) for display.
fn cell_vis(
    cell: &alacritty_terminal::term::cell::Cell,
    colors: &Colors,
    is_cursor: bool,
    selected: bool,
    selection_bg: [u8; 3],
) -> CellVis {
    let flags = cell.flags;
    let bold = flags.contains(Flags::BOLD);
    let mut fg = resolve(cell.fg, colors, DEFAULT_FG, bold);
    let mut bg = resolve(cell.bg, colors, DEFAULT_BG, false);
    if flags.contains(Flags::DIM) {
        fg = dim(fg);
    }
    let mut inverse = flags.contains(Flags::INVERSE);
    if is_cursor {
        inverse = !inverse; // block cursor = invert the cell
    }
    if inverse {
        std::mem::swap(&mut fg, &mut bg);
    }
    if flags.contains(Flags::HIDDEN) {
        fg = bg;
    }
    if selected {
        bg = selection_bg;
    }
    let underline = underline_kind(flags);
    // SGR 58 underline colour, if set; resolved like any other colour (else the renderer uses fg).
    let underline_color = cell.underline_color().map(|c| resolve(c, colors, fg, false));
    CellVis {
        // Never hand a control character to the glyph shaper — it renders as a tofu box.
        // Cells can carry `\0` (empty) or a raw `\t` (the column a tab advanced over); both
        // must display as blank, like the rest of the cells the tab skipped.
        c: if cell.c.is_control() { ' ' } else { cell.c },
        fg,
        bg,
        bold,
        italic: flags.contains(Flags::ITALIC),
        underline,
        underline_color,
        strike: flags.contains(Flags::STRIKEOUT),
        hyperlink: cell.hyperlink().is_some_and(|h| !is_file_uri(h.uri())),
        spacer: flags.contains(Flags::WIDE_CHAR_SPACER),
    }
}

/// Whether a URL is safe to hand to the OS opener — http/https only (§13: never open
/// `file:`, `javascript:`, or other schemes from terminal output).
fn is_safe_url(uri: &str) -> bool {
    let u = uri.trim();
    u.starts_with("http://") || u.starts_with("https://")
}

/// Find a plain http/https URL in `row` covering column `col` (for terminals that
/// don't emit OSC-8). Takes the whitespace-delimited token under the cursor, extracts
/// the URL within it, and trims trailing punctuation.
fn url_at(row: &str, col: usize) -> Option<String> {
    url_span_at(row, col).map(|(u, _, _)| u)
}

/// Like [`url_at`], but also returns the URL's **char-column span** on the row:
/// `(url, start_col, end_col_inclusive)` — used to highlight the hovered link.
fn url_span_at(row: &str, col: usize) -> Option<(String, usize, usize)> {
    let chars: Vec<char> = row.chars().collect();
    if col >= chars.len() || chars[col].is_whitespace() {
        return None;
    }
    let (mut start, mut end) = (col, col);
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    while end + 1 < chars.len() && !chars[end + 1].is_whitespace() {
        end += 1;
    }
    let token: String = chars[start..=end].iter().collect();
    let pos = token.find("https://").or_else(|| token.find("http://"))?;
    let url = token[pos..].trim_end_matches(|c: char| {
        matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '}' | '"' | '\'' | '!' | '?')
    });
    if !is_safe_url(url) {
        return None;
    }
    // `pos` is a byte offset into `token`; convert the prefix to a char count for the column.
    let url_start = start + token[..pos].chars().count();
    let url_end = url_start + url.chars().count() - 1;
    Some((url.to_string(), url_start, url_end))
}

fn rgb_arr(c: Rgb) -> [u8; 3] {
    [c.r, c.g, c.b]
}

fn dim(c: [u8; 3]) -> [u8; 3] {
    [
        (c[0] as f32 * 0.66) as u8,
        (c[1] as f32 * 0.66) as u8,
        (c[2] as f32 * 0.66) as u8,
    ]
}

/// Resolve an ANSI color to RGB, honoring OSC-set overrides then the built-in palette.
fn resolve(color: AnsiColor, colors: &Colors, _default: [u8; 3], bold: bool) -> [u8; 3] {
    match color {
        AnsiColor::Spec(rgb) => rgb_arr(rgb),
        AnsiColor::Indexed(i) => colors[i as usize].map(rgb_arr).unwrap_or_else(|| xterm256(i)),
        AnsiColor::Named(n) => {
            if let Some(rgb) = colors[n as usize] {
                return rgb_arr(rgb);
            }
            let idx = n as usize;
            if idx < 8 {
                ANSI16[idx + if bold { 8 } else { 0 }]
            } else if idx < 16 {
                ANSI16[idx]
            } else {
                match n {
                    NamedColor::Background => DEFAULT_BG,
                    NamedColor::DimForeground => dim(DEFAULT_FG),
                    _ => DEFAULT_FG, // Foreground / Cursor / Bright* / Dim*
                }
            }
        }
    }
}

/// The xterm 256-color palette for indices with no explicit override.
fn xterm256(i: u8) -> [u8; 3] {
    match i {
        0..=15 => ANSI16[i as usize],
        16..=231 => {
            let x = i - 16;
            let step = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
            [step(x / 36 % 6), step(x / 6 % 6), step(x % 6)]
        }
        _ => {
            let v = 8 + 10 * (i - 232);
            [v, v, v]
        }
    }
}

// --- wgpu: solid-quad pass + glyphon text ------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct QuadInstance {
    rect: [f32; 4],  // x, y, w, h in pixels
    color: [f32; 4], // rgba, target-space
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ScreenUniform {
    size: [f32; 2],
    _pad: [f32; 2],
}

const QUAD_SHADER: &str = r#"
struct Screen { size: vec2<f32>, _pad: vec2<f32> };
@group(0) @binding(0) var<uniform> screen: Screen;

struct VsOut { @builtin(position) pos: vec4<f32>, @location(0) color: vec4<f32> };

@vertex
fn vs(@builtin(vertex_index) vi: u32,
      @location(0) rect: vec4<f32>,
      @location(1) color: vec4<f32>) -> VsOut {
    let corner = vec2<f32>(f32(vi & 1u), f32((vi >> 1u) & 1u));
    let px = rect.xy + corner * rect.zw;
    let ndc = vec2<f32>(px.x / screen.size.x * 2.0 - 1.0, 1.0 - px.y / screen.size.y * 2.0);
    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.color = color;
    return out;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> { return in.color; }
"#;

/// One annulus sector for the `du` rings view. The quad pass can only place axis-aligned
/// rectangles, so a sector is drawn as its bounding quad and carved out per-fragment by
/// `ARC_SHADER`: `rect` is that quad, the rest is the sector it keeps.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ArcInstance {
    rect: [f32; 4],   // x, y, w, h in pixels — the sector's bounding box
    color: [f32; 4],  // rgba, target-space
    center: [f32; 2], // hub centre in pixels
    radii: [f32; 2],  // r0, r1
    angles: [f32; 2], // a0, a1 — radians clockwise from 12 o'clock, a0 <= a1
    _pad: [f32; 2],
}

/// A folder badge's `ArcInstance` radii and colour: a small dim dot for git, a larger accent
/// dot for git + Claude, an accent ring for Claude alone. They differ in size and fill, not
/// only in colour. The radii allow for the half-seam `ARC_SHADER` takes off each edge.
fn badge_shape(badge: Badge, cell_w: f32, theme: &Theme) -> ([f32; 2], [u8; 3]) {
    const SEAM: f32 = 0.75;
    let dot = |r: f32| [-2.0, r + SEAM]; // an inner edge below 0 leaves no hole in the middle
    let big = (cell_w * 0.36).max(2.5);
    match badge {
        Badge::Git => (dot((cell_w * 0.22).max(1.5)), blend(theme.bg, theme.fg, 0.55)),
        Badge::GitClaude => (dot(big), theme.badge),
        Badge::Claude => ([big - (big * 0.4).max(1.2) - SEAM, big + SEAM], theme.badge),
    }
}

/// Annulus-sector pass: the vertex stage expands each instance's bounding quad (as
/// `QUAD_SHADER` does) and hands the fragment stage the pixel it is shading; the fragment
/// stage converts to polar about the hub and keeps only what lies inside the sector.
///
/// The radial and angular edges are eroded by `GAP` **pixels** rather than by a constant
/// angle, so the seams between sectors stay the same visual width on every ring instead of
/// fanning out with radius, and `smoothstep` over one pixel antialiases all four edges —
/// which is what makes the thin outer rings legible. A sector spanning the whole turn (a
/// lone child) skips the angular test, or its own start and end would cut a seam at 12
/// o'clock.
const ARC_SHADER: &str = r#"
struct Screen { size: vec2<f32>, _pad: vec2<f32> };
@group(0) @binding(0) var<uniform> screen: Screen;

const TAU: f32 = 6.2831853;
const GAP: f32 = 0.75; // half the seam between neighbouring sectors, in pixels
const AA: f32 = 0.7;   // edge softening, in pixels

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) px: vec2<f32>,
    @location(2) center: vec2<f32>,
    @location(3) radii: vec2<f32>,
    @location(4) angles: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vi: u32,
      @location(0) rect: vec4<f32>,
      @location(1) color: vec4<f32>,
      @location(2) center: vec2<f32>,
      @location(3) radii: vec2<f32>,
      @location(4) angles: vec2<f32>) -> VsOut {
    let corner = vec2<f32>(f32(vi & 1u), f32((vi >> 1u) & 1u));
    let px = rect.xy + corner * rect.zw;
    let ndc = vec2<f32>(px.x / screen.size.x * 2.0 - 1.0, 1.0 - px.y / screen.size.y * 2.0);
    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.color = color;
    out.px = px;
    out.center = center;
    out.radii = radii;
    out.angles = angles;
    return out;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    let d = in.px - in.center;
    let r = length(d);
    // Angle from 12 o'clock, increasing clockwise, lifted into [0, TAU).
    var ang = atan2(d.x, -d.y);
    if (ang < 0.0) { ang = ang + TAU; }

    // Radial edges: erode by GAP, soften over AA.
    let r_in = smoothstep(in.radii.x + GAP - AA, in.radii.x + GAP + AA, r);
    let r_out = 1.0 - smoothstep(in.radii.y - GAP - AA, in.radii.y - GAP + AA, r);

    // Angular edges: GAP and AA are pixel distances, so divide by the radius to get the
    // angle they subtend here. A full turn has no neighbours to separate from.
    var a_in = 1.0;
    var a_out = 1.0;
    if (in.angles.y - in.angles.x < TAU - 0.001) {
        let rr = max(r, 1.0);
        let g = GAP / rr;
        let e = AA / rr;
        // A sector may be sampled a turn away from where it was laid out (its span can run
        // up to TAU, while `ang` wrapped into [0, TAU)); test both and keep the better.
        let lo = in.angles.x;
        let hi = in.angles.y;
        let a1 = smoothstep(lo + g - e, lo + g + e, ang) * (1.0 - smoothstep(hi - g - e, hi - g + e, ang));
        let w = ang + TAU;
        let a2 = smoothstep(lo + g - e, lo + g + e, w) * (1.0 - smoothstep(hi - g - e, hi - g + e, w));
        a_in = max(a1, a2);
        a_out = 1.0;
    }

    let cover = r_in * r_out * a_in * a_out;
    if (cover < 0.004) { discard; }
    return vec4<f32>(in.color.rgb, in.color.a * cover);
}
"#;

const IMAGE_SHADER: &str = r#"
struct Screen { size: vec2<f32>, _pad: vec2<f32> };
@group(0) @binding(0) var<uniform> screen: Screen;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var samp: sampler;

struct VsOut { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };

@vertex
fn vs(@builtin(vertex_index) vi: u32, @location(0) rect: vec4<f32>) -> VsOut {
    let corner = vec2<f32>(f32(vi & 1u), f32((vi >> 1u) & 1u));
    let px = rect.xy + corner * rect.zw;
    let ndc = vec2<f32>(px.x / screen.size.x * 2.0 - 1.0, 1.0 - px.y / screen.size.y * 2.0);
    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = corner;
    return out;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> { return textureSample(tex, samp, in.uv); }
"#;

/// Target-agnostic render core: owns the device/queue, glyphon pipeline, and the
/// solid-quad pipeline. `paint` draws a `Snapshot` into any texture view (a window
/// surface frame, or an offscreen texture for `--capture`).
/// Measure a monospace cell's advance for the given font (shape 20 'M's, average).
fn measure_cell_w(fs: &mut FontSystem, size: f32, line_h: f32, family: &str) -> f32 {
    measure_advance(fs, size, line_h, family, "MMMMMMMMMMMMMMMMMMMM").unwrap_or(size * 0.6)
}

/// Average shaped advance of the `probe` string's glyphs (its rendered width ÷ char count), or
/// `None` when nothing shaped. Advanced shaping so a probe glyph the primary font lacks (a CJK
/// ideograph) resolves through fallback — used to size the wide-cell letter-spacing pad.
fn measure_advance(fs: &mut FontSystem, size: f32, line_h: f32, family: &str, probe: &str) -> Option<f32> {
    let n = probe.chars().count().max(1) as f32;
    let mut buf = Buffer::new(fs, Metrics::new(size, line_h));
    buf.set_size(Some(8192.0), Some(line_h));
    buf.set_text(probe, &Attrs::new().family(family_of(family)), Shaping::Advanced, None);
    buf.shape_until_scroll(fs, false);
    buf.layout_runs().next().map(|r| r.line_w / n).filter(|w| *w > 0.1)
}


struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    srgb: bool,
    cell_w: f32,
    line_h: f32,
    font_system: FontSystem,
    swash_cache: SwashCache,
    viewport: Viewport,
    atlas: TextAtlas,
    text_renderer: TextRenderer,
    buffer: Buffer,
    tab_buffers: Vec<Buffer>,     // one per tab-bar label, grown lazily
    search_buffer: Buffer,        // the search-bar text
    toast_buffer: Buffer,         // the transient corner message
    palette_buffers: Vec<Buffer>, // [0] = query line, [1..] = result rows
    panel_title_buffer: Buffer, // bottom-panel header (man/preview)
    panel_body_buffer: Buffer,  // bottom-panel body (multi-line)
    help_buffer: Buffer,        // keyboard-shortcut help overlay (title + rows)
    help_close_buffer: Buffer,  // the help overlay's ✕ close button glyph
    preedit_buffer: Buffer,     // IME preedit (composition) text
    du_title_buffer: Buffer,    // du treemap breadcrumb / status strip
    du_buffers: Vec<Buffer>,    // one per treemap box label, grown lazily
    pane_buffers: Vec<Buffer>,  // one grid text buffer per split pane, grown lazily
    grid_font_size: f32,        // point size the grid buffers use (for lazily-grown pane buffers)
    quad_pipeline: wgpu::RenderPipeline,
    arc_pipeline: wgpu::RenderPipeline, // `du` rings view (annulus sectors)
    quad_uniform: wgpu::Buffer,
    quad_bind_group: wgpu::BindGroup,
    // inline images
    image_pipeline: wgpu::RenderPipeline,
    image_bgl: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    image_textures: HashMap<u64, (wgpu::Texture, wgpu::BindGroup)>,
    images: Arc<Mutex<ImageStore>>,
    theme: Theme,
    font_family: String,
    cursor_style: CursorStyle,
    ligatures: bool, // grid text uses Advanced shaping when on, Basic (no ligatures) off
    opacity: f32,    // background clear alpha (1.0 = opaque)
    premultiplied: bool, // surface alpha mode is premultiplied → premultiply the clear
}

impl Renderer {
    #[allow(clippy::too_many_arguments)]
    fn new(
        device: wgpu::Device,
        queue: wgpu::Queue,
        format: wgpu::TextureFormat,
        images: Arc<Mutex<ImageStore>>,
        theme: Theme,
        font_size: f32,
        font_family: String,
        cursor_style: CursorStyle,
        ligatures: bool,
        opacity: f32,
        premultiplied: bool,
    ) -> Self {
        let srgb = format.is_srgb();
        let line_h = (font_size * 1.2).ceil();
        let mut font_system = FontSystem::new();
        let swash_cache = SwashCache::new();
        let cache = Cache::new(&device);
        let viewport = Viewport::new(&device, &cache);
        let mut atlas = TextAtlas::new(&device, &queue, &cache, format);
        let text_renderer =
            TextRenderer::new(&mut atlas, &device, wgpu::MultisampleState::default(), None);

        // Measure the monospace advance so the quad grid lines up with the glyphs.
        let cell_w = measure_cell_w(&mut font_system, font_size, line_h, &font_family);
        let buffer = Buffer::new(&mut font_system, Metrics::new(font_size, line_h));
        let search_buffer = Buffer::new(&mut font_system, Metrics::new(font_size, line_h));
        let toast_buffer = Buffer::new(&mut font_system, Metrics::new(font_size, line_h));
        let panel_title_buffer = Buffer::new(&mut font_system, Metrics::new(font_size, line_h));
        let panel_body_buffer = Buffer::new(&mut font_system, Metrics::new(font_size, line_h));
        let help_buffer = Buffer::new(&mut font_system, Metrics::new(font_size, line_h));
        let help_close_buffer = Buffer::new(&mut font_system, Metrics::new(font_size, line_h));
        let preedit_buffer = Buffer::new(&mut font_system, Metrics::new(font_size, line_h));
        let du_title_buffer = Buffer::new(&mut font_system, Metrics::new(font_size, line_h));

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("quad"),
            source: wgpu::ShaderSource::Wgsl(QUAD_SHADER.into()),
        });
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("quad-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let quad_uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("quad-uniform"),
            size: std::mem::size_of::<ScreenUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let quad_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("quad-bg"),
            layout: &bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: quad_uniform.as_entire_binding(),
            }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("quad-layout"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        const ATTRS: [wgpu::VertexAttribute; 2] =
            wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4];
        let quad_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("quad-pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<QuadInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &ATTRS,
                })],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        // Arc pipeline: the `du` rings view's annulus sectors. Same instanced triangle-strip
        // quad and same group-0 screen uniform as the quad pass (the fragment stage needs no
        // uniform — it gets its pixel as a varying), with a wider instance layout.
        let arc_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("arc"),
            source: wgpu::ShaderSource::Wgsl(ARC_SHADER.into()),
        });
        const ARC_ATTRS: [wgpu::VertexAttribute; 5] = wgpu::vertex_attr_array![
            0 => Float32x4, 1 => Float32x4, 2 => Float32x2, 3 => Float32x2, 4 => Float32x2
        ];
        let arc_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("arc-pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &arc_shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<ArcInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &ARC_ATTRS,
                })],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &arc_shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        // Image pipeline: group 0 = screen uniform (reuses `bgl`), group 1 = texture+sampler.
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("image-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let image_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("image-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let image_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("image"),
            source: wgpu::ShaderSource::Wgsl(IMAGE_SHADER.into()),
        });
        let image_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("image-layout"),
            bind_group_layouts: &[Some(&bgl), Some(&image_bgl)],
            immediate_size: 0,
        });
        const IMG_ATTRS: [wgpu::VertexAttribute; 1] = wgpu::vertex_attr_array![0 => Float32x4];
        let image_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("image-pipeline"),
            layout: Some(&image_layout),
            vertex: wgpu::VertexState {
                module: &image_shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: 16,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &IMG_ATTRS,
                })],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &image_shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        Self {
            device,
            queue,
            srgb,
            cell_w,
            line_h,
            font_system,
            swash_cache,
            viewport,
            atlas,
            text_renderer,
            buffer,
            tab_buffers: Vec::new(),
            search_buffer,
            toast_buffer,
            palette_buffers: Vec::new(),
            panel_title_buffer,
            panel_body_buffer,
            help_buffer,
            help_close_buffer,
            preedit_buffer,
            du_title_buffer,
            du_buffers: Vec::new(),
            pane_buffers: Vec::new(),
            grid_font_size: font_size,
            quad_pipeline,
            arc_pipeline,
            quad_uniform,
            quad_bind_group,
            image_pipeline,
            image_bgl,
            sampler,
            image_textures: HashMap::new(),
            images,
            theme,
            font_family,
            cursor_style,
            ligatures,
            opacity,
            premultiplied,
        }
    }

    /// Upload any newly-added images to GPU textures and drop textures for evicted
    /// images. Returns the per-image draw rects (in pixels) for the current frame.
    fn sync_images(&mut self, offset: i32, history: usize, top: f32, w: u32, h: u32) -> Vec<(u64, [f32; 4], i32)> {
        let mut rects = Vec::new();
        let Ok(mut store) = self.images.lock() else {
            return rects;
        };
        let live: std::collections::HashSet<u64> = store.images.iter().map(|i| i.id).collect();
        self.image_textures.retain(|id, _| live.contains(id));

        for img in &mut store.images {
            // Lazily upload the pixels the first time we see this image.
            if let Some(rgba) = img.rgba.take() {
                let size = wgpu::Extent3d {
                    width: img.width,
                    height: img.height,
                    depth_or_array_layers: 1,
                };
                let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("image"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8UnormSrgb,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                self.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &rgba,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(img.width * 4),
                        rows_per_image: Some(img.height),
                    },
                    size,
                );
                let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
                let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("image-bg"),
                    layout: &self.image_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                        },
                    ],
                });
                self.image_textures.insert(img.id, (tex, bind));
            }
            // Place at (col, absolute anchor + display_offset). Size is `c=`/`r=` scaled to
            // the cell metrics when requested, else the natural pixel size.
            let x = PAD + img.col as f32 * self.cell_w;
            let y = top + image_row(img.anchor, img.base_history, history, offset) as f32 * self.line_h;
            let (dw, dh) = image_display_size(
                (img.width, img.height),
                img.disp_cols,
                img.disp_rows,
                self.cell_w,
                self.line_h,
            );
            if x < w as f32 && y < h as f32 && y + dh > 0.0 {
                rects.push((img.id, [x, y, dw, dh], img.z));
            }
        }
        rects
    }

    /// Re-apply theme + font at runtime (live config reload). Re-measures the cell
    /// advance and rebuilds the text buffer for the new metrics.
    fn apply_config(
        &mut self,
        theme: Theme,
        font_size: f32,
        font_family: String,
        cursor_style: CursorStyle,
        ligatures: bool,
    ) {
        self.theme = theme;
        self.font_family = font_family;
        self.cursor_style = cursor_style;
        self.ligatures = ligatures;
        self.line_h = (font_size * 1.2).ceil();
        self.cell_w = measure_cell_w(&mut self.font_system, font_size, self.line_h, &self.font_family);
        self.buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, self.line_h));
        self.search_buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, self.line_h));
        self.toast_buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, self.line_h));
        self.panel_title_buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, self.line_h));
        self.panel_body_buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, self.line_h));
        self.help_buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, self.line_h));
        self.help_close_buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, self.line_h));
        self.preedit_buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, self.line_h));
        self.du_title_buffer = Buffer::new(&mut self.font_system, Metrics::new(font_size, self.line_h));
        self.du_buffers.clear();
        self.pane_buffers.clear();
        self.grid_font_size = font_size;
        // Overlay row buffers carry the old line height — drop so they're rebuilt.
        self.tab_buffers.clear();
        self.palette_buffers.clear();
    }

    /// Point the renderer at a different tab's image layer (on tab switch); drop the
    /// previous tab's GPU textures (re-uploaded lazily on the next paint).
    fn set_images(&mut self, images: Arc<Mutex<ImageStore>>) {
        self.image_textures.clear();
        self.images = images;
    }

    fn chan(&self, v: u8) -> f32 {
        let n = v as f32 / 255.0;
        if self.srgb {
            if n <= 0.04045 {
                n / 12.92
            } else {
                ((n + 0.055) / 1.055).powf(2.4)
            }
        } else {
            n
        }
    }

    fn color4(&self, rgb: [u8; 3]) -> [f32; 4] {
        [self.chan(rgb[0]), self.chan(rgb[1]), self.chan(rgb[2]), 1.0]
    }

    /// Like [`color4`] but with an explicit alpha (the quad pipeline is ALPHA_BLENDING),
    /// for the AI card's soft drop-shadow.
    fn color4a(&self, rgb: [u8; 3], a: f32) -> [f32; 4] {
        [self.chan(rgb[0]), self.chan(rgb[1]), self.chan(rgb[2]), a]
    }

    /// Draw `snap` into `view` (size `w`×`h`). Submits its own command buffer; does
    /// not present or read back — the caller owns the target's lifecycle.
    /// Tab-bar background/segment quads (no-op with ≤1 tab): a dim strip, the active
    /// segment filled with the terminal bg + a cursor-colored accent, thin separators.
    fn tab_bar_quads(&self, tabs: &[String], active: usize, w: u32, out: &mut Vec<QuadInstance>) {
        if tabs.len() <= 1 {
            return;
        }
        let bar_bg = blend(self.theme.bg, self.theme.fg, 0.10);
        let sep = blend(self.theme.bg, self.theme.fg, 0.28);
        out.push(QuadInstance { rect: [0.0, 0.0, w as f32, TAB_BAR_H], color: self.color4(bar_bg) });
        let area = tabs_area_w(w as f32);
        let tabw = area / tabs.len() as f32;
        for i in 0..tabs.len() {
            let x = i as f32 * tabw;
            if i == active {
                out.push(QuadInstance {
                    rect: [x, 0.0, tabw, TAB_BAR_H],
                    color: self.color4(self.theme.bg),
                });
                out.push(QuadInstance {
                    rect: [x, TAB_BAR_H - 2.0, tabw, 2.0],
                    color: self.color4(self.theme.cursor),
                });
            }
            if i > 0 {
                out.push(QuadInstance {
                    rect: [x, 4.0, 1.0, TAB_BAR_H - 8.0],
                    color: self.color4(sep),
                });
            }
        }
        // The "+" new-tab button: a divider, then a plus glyph drawn as two bars.
        out.push(QuadInstance { rect: [area, 4.0, 1.0, TAB_BAR_H - 8.0], color: self.color4(sep) });
        let (cx, cy) = (area + NEW_TAB_W / 2.0, TAB_BAR_H / 2.0);
        let (arm, thick) = (6.0, 2.0);
        let plus = blend(self.theme.bg, self.theme.fg, 0.75);
        out.push(QuadInstance { rect: [cx - arm, cy - thick / 2.0, arm * 2.0, thick], color: self.color4(plus) });
        out.push(QuadInstance { rect: [cx - thick / 2.0, cy - arm, thick, arm * 2.0], color: self.color4(plus) });
    }

    /// Shape each tab's label into its own reusable buffer (grown lazily). No-op when
    /// the bar is hidden. Active label uses the theme fg; inactive labels fade toward bg.
    fn shape_tab_labels(&mut self, tabs: &[String], active: usize, w: u32) {
        if tabs.len() <= 1 {
            return;
        }
        while self.tab_buffers.len() < tabs.len() {
            let b = Buffer::new(&mut self.font_system, Metrics::new(13.0, self.line_h));
            self.tab_buffers.push(b);
        }
        let tabw = tabs_area_w(w as f32) / tabs.len() as f32;
        let inactive = blend(self.theme.fg, self.theme.bg, 0.45);
        for (i, title) in tabs.iter().enumerate() {
            let label = tab_label(title, i);
            let c = if i == active { self.theme.fg } else { inactive };
            let attrs = Attrs::new()
                .family(family_of(&self.font_family))
                .color(Color::rgb(c[0], c[1], c[2]));
            let buf = &mut self.tab_buffers[i];
            buf.set_size(Some((tabw - 16.0).max(1.0)), Some(TAB_BAR_H));
            buf.set_rich_text([(label.as_str(), attrs)], &Attrs::new(), Shaping::Advanced, None);
            buf.shape_until_scroll(&mut self.font_system, false);
        }
    }

    /// Shape the palette's query line (buffer 0) + visible result rows (1..) into their
    /// reusable buffers. Row buffers are grown lazily and reused across frames.
    fn shape_palette(&mut self, p: &PaletteView, w: u32, rowh: f32) {
        let need = p.rows.len() + 1;
        let fs = self.line_h / 1.2;
        while self.palette_buffers.len() < need {
            let b = Buffer::new(&mut self.font_system, Metrics::new(fs, self.line_h));
            self.palette_buffers.push(b);
        }
        let fam = family_of(&self.font_family);
        let fg = self.theme.fg;
        let hit = self.theme.cursor; // matched chars emphasized in the accent color
        let width = (w as f32 - 2.0 * PAD - 16.0).max(1.0);
        // Row 0: the query line with a caret.
        {
            let attrs = Attrs::new().family(fam).color(Color::rgb(fg[0], fg[1], fg[2]));
            let query = format!("> {}\u{2582}", p.query);
            let buf = &mut self.palette_buffers[0];
            buf.set_size(Some(width), Some(rowh));
            buf.set_rich_text([(query.as_str(), attrs)], &Attrs::new(), Shaping::Advanced, None);
            buf.shape_until_scroll(&mut self.font_system, false);
        }
        // Rows 1..: command names with matched characters emphasized (spec §6).
        for (ri, m) in p.rows.iter().enumerate() {
            // Coalesce consecutive chars of the same hit/non-hit state into spans.
            let mut spans: Vec<(String, bool)> = Vec::new();
            // `m.hits` is already sorted and deduplicated; walk it with an index.
            let mut hit_idx = 0;
            let hits = &m.hits;
            for (ci, ch) in m.name.chars().enumerate() {
                let is_hit = hit_idx < hits.len() && hits[hit_idx] == ci;
                if is_hit {
                    hit_idx += 1;
                }
                match spans.last_mut() {
                    Some((s, sh)) if *sh == is_hit => s.push(ch),
                    _ => spans.push((ch.to_string(), is_hit)),
                }
            }
            let buf = &mut self.palette_buffers[ri + 1];
            buf.set_size(Some(width), Some(rowh));
            buf.set_rich_text(
                spans.iter().map(|(s, h)| {
                    let c = if *h { hit } else { fg };
                    let mut a = Attrs::new().family(fam).color(Color::rgb(c[0], c[1], c[2]));
                    if *h {
                        a = a.weight(Weight::BOLD);
                    }
                    (s.as_str(), a)
                }),
                &Attrs::new(),
                Shaping::Advanced,
                None,
            );
            buf.shape_until_scroll(&mut self.font_system, false);
        }
    }

    /// Shape the treemap's breadcrumb strip and per-box labels (name + size) into reusable
    /// buffers, returning `(buffer index, left, top, clip-bounds)` for each labelled box —
    /// only boxes large enough to read get a label. During a message (scanning/timeout) the
    /// strip shows the message and no boxes are labelled.
    fn shape_du(&mut self, du: &DuView, w: u32, top: f32) -> Vec<(usize, f32, f32, TextBounds)> {
        let fam = family_of(&self.font_family);
        let fg = self.theme.fg;
        // Breadcrumb / status strip.
        let strip = du.msg.unwrap_or(du.title);
        self.du_title_buffer.set_size(Some(w as f32 - 2.0 * PAD), Some(self.line_h));
        self.du_title_buffer.set_rich_text(
            [(strip, Attrs::new().family(fam).color(Color::rgb(fg[0], fg[1], fg[2])).weight(Weight::BOLD))],
            &Attrs::new(),
            Shaping::Advanced,
            None,
        );
        self.du_title_buffer.shape_until_scroll(&mut self.font_system, false);

        let mut labels = Vec::new();
        if du.msg.is_some() {
            return labels;
        }
        if du.rings {
            self.shape_du_rings(du, &mut labels);
            return labels;
        }
        while self.du_buffers.len() < du.boxes.len() {
            let b = Buffer::new(&mut self.font_system, Metrics::new((self.line_h / 1.45).max(9.0), self.line_h));
            self.du_buffers.push(b);
        }
        let label_col = Color::rgb(0xf2, 0xf4, 0xf7);
        for (i, b) in du.boxes.iter().enumerate() {
            // Only label boxes big enough to hold a readable name + size.
            if b.rect[2] < 48.0 || b.rect[3] < self.line_h * 1.4 {
                continue;
            }
            let text = format!("{}\n{}", b.name, fmt_kib(b.size_kb));
            let buf = &mut self.du_buffers[i];
            buf.set_size(Some((b.rect[2] - 8.0).max(1.0)), Some((b.rect[3] - 5.0).max(1.0)));
            buf.set_rich_text(
                [(text.as_str(), Attrs::new().family(fam).color(label_col))],
                &Attrs::new(),
                Shaping::Advanced,
                None,
            );
            buf.shape_until_scroll(&mut self.font_system, false);
            let _ = top; // (strip sits at `top`; labels clip to their own box)
            labels.push((
                i,
                b.rect[0] + 4.0,
                b.rect[1] + 3.0,
                TextBounds {
                    left: b.rect[0] as i32,
                    top: b.rect[1] as i32,
                    right: (b.rect[0] + b.rect[2]) as i32,
                    bottom: (b.rect[1] + b.rect[3]) as i32,
                },
            ));
        }
        labels
    }

    /// Label the rings (spec-du-rings.md §4): the hub carries the directory in view, and a
    /// sector is labelled only where a horizontal label fits inside it — the chord at its
    /// mid radius by the ring's thickness is all the room there is, and text cannot be
    /// rotated to follow the curve (glyphon 0.12 has no per-text-area transform). Sectors
    /// too narrow to label are named by the strip's hover readout instead.
    ///
    /// Labels are centre-aligned in a box centred on the sector's centroid, so each sits in
    /// the middle of its own band rather than against one edge.
    fn shape_du_rings(&mut self, du: &DuView, labels: &mut Vec<(usize, f32, f32, TextBounds)>) {
        let fam = family_of(&self.font_family);
        let label_col = Color::rgb(0xf2, 0xf4, 0xf7);
        // One buffer per sector, plus one for the hub.
        while self.du_buffers.len() < du.arcs.len() + 1 {
            let b = Buffer::new(&mut self.font_system, Metrics::new((self.line_h / 1.45).max(9.0), self.line_h));
            self.du_buffers.push(b);
        }
        let shape = |buf: &mut Buffer,
                         fs: &mut FontSystem,
                         text: &str,
                         col: Color,
                         bold: bool,
                         at: [f32; 2],
                         bw: f32,
                         bh: f32| {
            buf.set_size(Some(bw.max(1.0)), Some(bh));
            let mut attrs = Attrs::new().family(fam).color(col);
            if bold {
                attrs = attrs.weight(Weight::BOLD);
            }
            buf.set_rich_text([(text, attrs)], &Attrs::new(), Shaping::Advanced, None);
            for line in buf.lines.iter_mut() {
                line.set_align(Some(Align::Center));
            }
            buf.shape_until_scroll(fs, false);
            let (left, top) = (at[0] - 0.5 * bw, at[1] - 0.5 * bh);
            (
                left,
                top,
                TextBounds {
                    left: left as i32,
                    top: top as i32,
                    right: (left + bw) as i32,
                    bottom: (top + bh) as i32,
                },
            )
        };
        for (i, a) in du.arcs.iter().enumerate() {
            let (pos, room, thick) = arc_label_box(a);
            if room < 46.0 || thick < self.line_h * 1.25 {
                continue;
            }
            // Two lines (name + size) only where the band is thick enough for both.
            let two = thick >= self.line_h * 2.3;
            let text = if two {
                format!("{}\n{}", a.name, fmt_kib(a.size_kb))
            } else {
                a.name.clone()
            };
            let bw = room.min(220.0) - 6.0;
            let bh = if two { self.line_h * 2.0 } else { self.line_h };
            let (l, t, b) = shape(
                &mut self.du_buffers[i],
                &mut self.font_system,
                &text,
                label_col,
                false,
                pos,
                bw,
                bh,
            );
            labels.push((i, l, t, b));
        }
        if let Some((center, r, text)) = du.hub {
            let fg = self.theme.fg;
            let idx = du.arcs.len();
            let bw = r * 1.7;
            let bh = self.line_h * 2.0;
            let (l, t, b) = shape(
                &mut self.du_buffers[idx],
                &mut self.font_system,
                text,
                Color::rgb(fg[0], fg[1], fg[2]),
                true,
                *center,
                bw,
                bh,
            );
            labels.push((idx, l, t, b));
        }
    }

    /// Emit the decoration quads for a cell's underline `kind` at `(x, y)` in `color`. Single is
    /// one line; double is two; dotted/dashed are runs of short segments; curly is a coarse
    /// zigzag (the solid-quad approximation of an undercurl).
    fn push_underline(&self, kind: UnderlineKind, x: f32, y: f32, color: [f32; 4], out: &mut Vec<QuadInstance>) {
        let w = self.cell_w;
        let base = y + self.line_h - 2.0;
        match kind {
            UnderlineKind::None => {}
            UnderlineKind::Single => out.push(QuadInstance { rect: [x, base, w, 1.5], color }),
            UnderlineKind::Double => {
                out.push(QuadInstance { rect: [x, base - 1.5, w, 1.0], color });
                out.push(QuadInstance { rect: [x, base + 1.0, w, 1.0], color });
            }
            UnderlineKind::Dotted => {
                let mut i = 0.0;
                while i < w {
                    out.push(QuadInstance { rect: [x + i, base, 1.5, 1.5], color });
                    i += 3.0;
                }
            }
            UnderlineKind::Dashed => {
                let mut i = 0.0;
                while i < w {
                    out.push(QuadInstance { rect: [x + i, base, 3.0, 1.5], color });
                    i += 5.0;
                }
            }
            UnderlineKind::Curly => {
                // Alternate the segment's y each step so it reads as a wave.
                let (mut i, mut up) = (0.0, true);
                while i < w {
                    let yy = if up { base - 1.0 } else { base + 1.0 };
                    out.push(QuadInstance { rect: [x + i, yy, 2.5, 1.5], color });
                    i += 2.0;
                    up = !up;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint(&mut self, panes: &[PaneRender], dividers: &[[f32; 4]], view: &wgpu::TextureView, w: u32, h: u32, tabs: &[String], active: usize, search: Option<&str>, palette: Option<&PaletteView>, panel: Option<&PanelView>, help: Option<&[(String, String)]>, ai: Option<&AiCard>, du: Option<&DuView>, preedit: Option<(&str, usize, usize, usize)>, bell: bool, toast: Option<&ToastView>) {
        // The grid starts below the tab bar when it's shown (more than one tab); the
        // search bar and the bottom panel (man page / command preview) each overlay a
        // strip/panel at the bottom.
        let top = top_offset(tabs.len());
        let panel_header_h = self.line_h + 6.0;
        let panel_top = panel
            .map(|pv| {
                let n = pv.body.lines().count().max(1) as f32;
                (h as f32 - (panel_header_h + n * self.line_h + 6.0)).max(top)
            })
            .unwrap_or(h as f32);
        let grid_bottom = {
            let sb = if search.is_some() { (h as f32 - SEARCH_H).max(0.0) } else { h as f32 };
            sb.min(panel_top)
        };
        // The command palette drops down as a full-width panel below the tab bar.
        let pal_rowh = self.line_h + 6.0;
        let pal_top = top + 2.0;
        let pal_bottom = palette
            .map(|p| pal_top + pal_rowh * (p.rows.len() as f32 + 1.0) + 8.0)
            .unwrap_or(pal_top);
        // The help overlay is a top panel too (title line + a blank + one row each).
        let help_top = top + 2.0;
        let help_bottom = help
            .map(|rows| help_top + (rows.len() as f32 + 3.0) * self.line_h + 12.0)
            .unwrap_or(help_top);
        // Grid text is clipped below whichever top panel is open so it doesn't show
        // through (clamped so a panel taller than the window leaves a valid grid area).
        let grid_top = if help.is_some() {
            help_bottom.min(grid_bottom)
        } else if palette.is_some() {
            pal_bottom.min(grid_bottom)
        } else {
            top
        };
        // AI centered card: geometry as (x, y, w, h). The body is shaped **now** (into the
        // idle panel buffers) so the card height matches the WRAPPED line count, not the
        // raw newline count — then the grid is hole-punched behind it and its decorations
        // suppressed, so it floats cleanly. (Only one overlay is open at a time, so reusing
        // the panel buffers is safe.)
        let ai_inner_pad = 16.0;
        let ai_header_h = self.line_h + 12.0;
        let ai_card = if let Some(c) = ai {
            let cw = (w as f32 * 0.62).clamp(420.0, (w as f32 - 64.0).max(220.0));
            let width = (cw - 2.0 * ai_inner_pad).max(1.0);
            let fam = family_of(&self.font_family);
            let hi = self.theme.cursor;
            self.panel_title_buffer.set_size(Some(width), Some(ai_header_h));
            self.panel_title_buffer.set_rich_text(
                [(c.title, Attrs::new().family(fam).color(Color::rgb(hi[0], hi[1], hi[2])).weight(Weight::BOLD))],
                &Attrs::new(),
                Shaping::Advanced,
                None,
            );
            self.panel_title_buffer.shape_until_scroll(&mut self.font_system, false);
            self.panel_body_buffer.set_size(Some(width), Some(h as f32));
            self.panel_body_buffer.set_rich_text(
                c.body_spans.iter().map(|(s, col, bold, italic)| {
                    let mut a = Attrs::new().family(fam).color(Color::rgb(col[0], col[1], col[2]));
                    if *bold {
                        a = a.weight(Weight::BOLD);
                    }
                    if *italic {
                        a = a.style(Style::Italic);
                    }
                    (s.as_str(), a)
                }),
                &Attrs::new(),
                Shaping::Advanced,
                None,
            );
            self.panel_body_buffer.shape_until_scroll(&mut self.font_system, false);
            let body_lines = self.panel_body_buffer.layout_runs().count().max(1);
            let ch = ai_inner_pad * 2.0 + ai_header_h + body_lines as f32 * self.line_h;
            let cx = ((w as f32 - cw) / 2.0).max(0.0);
            let cy = ((h as f32 - ch) / 2.0).max(top + 12.0);
            Some((cx, cy, cw, ch))
        } else {
            None
        };
        let (cellw, lineh) = (self.cell_w, self.line_h);
        // True when a cell at (x, y) overlaps the card (so its glyph/deco is hidden).
        let hits_card = |x: f32, y: f32| {
            ai_card.is_some_and(|(cx, cy, cw, ch)| {
                x + cellw > cx && x < cx + cw && y + lineh > cy && y < cy + ch
            })
        };
        // Background/cursor quads (drawn under the text) and decoration quads
        // (underline/strikethrough, drawn over it).
        let mut bg_quads: Vec<QuadInstance> = Vec::new();
        let mut deco_quads: Vec<QuadInstance> = Vec::new();
        // `du` rings sectors — their own pipeline, drawn over `bg_quads` and under the text.
        let mut arc_quads: Vec<ArcInstance> = Vec::new();
        // Tab-bar segment quads render first, under everything.
        self.tab_bar_quads(tabs, active, w, &mut bg_quads);
        // Grid cell backgrounds, decorations, and the cursor — per pane. Each pane draws
        // inside its column [vp_x, vp_x + vp_w] (full width when there's a single pane).
        for pane in panes {
            let (vp_x, snap) = (pane.x, pane.snap);
            let (vp_y, clip_top, clip_bot) = pane_band(pane.y, pane.h, grid_top, grid_bottom);
            for r in 0..snap.rows {
                let y = vp_y + r as f32 * self.line_h;
                let row_visible = y >= clip_top - 0.5 && y + self.line_h <= clip_bot + 0.5;
                for c in 0..snap.cols {
                    let cell = snap.cell(r, c);
                    let x = vp_x + PAD + c as f32 * self.cell_w;
                    if cell.bg != self.theme.bg {
                        bg_quads.push(QuadInstance { rect: [x, y, self.cell_w + 0.5, self.line_h], color: self.color4(cell.bg) });
                    }
                    // Ctrl-hovered link: a brighter, thicker accent underline over the whole
                    // link (drawn even for plain URLs, whose cells carry no underline flag).
                    let hovered = pane
                        .hovered_link
                        .is_some_and(|(hr, cs, ce)| r == hr && c >= cs && c <= ce);
                    if row_visible && !hits_card(x, y) && hovered {
                        deco_quads.push(QuadInstance { rect: [x, y + self.line_h - 2.5, self.cell_w, 2.0], color: self.color4(self.theme.cursor) });
                    } else if row_visible && !hits_card(x, y) {
                        // SGR underline (any of the five styles); a hyperlink underlines plain.
                        let kind = if cell.underline != UnderlineKind::None {
                            cell.underline
                        } else if cell.hyperlink {
                            UnderlineKind::Single
                        } else {
                            UnderlineKind::None
                        };
                        if kind != UnderlineKind::None {
                            let col = self.color4(cell.underline_color.unwrap_or(cell.fg));
                            self.push_underline(kind, x, y, col, &mut deco_quads);
                        }
                    }
                    if row_visible && !hits_card(x, y) && cell.strike {
                        deco_quads.push(QuadInstance { rect: [x, y + self.line_h * 0.45, self.cell_w, 1.5], color: self.color4(cell.fg) });
                    }
                }
            }
            // Bar/underline cursor (block inverts its cell in build_snapshot). The focused
            // pane's cursor is bright; an unfocused pane fades it toward the background.
            if let Some((r, c)) = snap.cursor.filter(|(r, _)| {
                let y = vp_y + *r as f32 * self.line_h;
                y >= clip_top - 0.5 && y + self.line_h <= clip_bot + 0.5
            }) {
                let (x, y) = (vp_x + PAD + c as f32 * self.cell_w, vp_y + r as f32 * self.line_h);
                let rect = match snap.cursor_style {
                    CursorStyle::Bar => Some([x, y, 2.0, self.line_h]),
                    CursorStyle::Underline => Some([x, y + self.line_h - 2.0, self.cell_w, 2.0]),
                    CursorStyle::Block => None,
                };
                let col = if pane.focused { self.theme.cursor } else { blend(self.theme.bg, self.theme.cursor, 0.5) };
                if let (Some(rect), false) = (rect, hits_card(x, y)) {
                    deco_quads.push(QuadInstance { rect, color: self.color4(col) });
                }
            }
        }
        // Divider rules between sibling panes (a vertical rule between columns, a horizontal one
        // between rows), each supplied as an absolute pixel rect by the layout tree. Clip to the
        // grid band so an open top/bottom overlay doesn't paint a stray rule over it.
        let div = self.color4(blend(self.theme.bg, self.theme.fg, 0.28));
        for &[dx, dy, dw, dh] in dividers {
            let y0 = dy.max(grid_top);
            let y1 = (dy + dh).min(grid_bottom);
            if y1 > y0 {
                bg_quads.push(QuadInstance { rect: [dx, y0, dw, y1 - y0], color: div });
            }
        }
        // Search bar: an opaque strip at the bottom (drawn over the grid) + a top rule.
        if search.is_some() {
            let bar_bg = blend(self.theme.bg, self.theme.fg, 0.14);
            let rule = blend(self.theme.bg, self.theme.fg, 0.30);
            bg_quads.push(QuadInstance {
                rect: [0.0, grid_bottom, w as f32, SEARCH_H],
                color: self.color4(bar_bg),
            });
            bg_quads.push(QuadInstance {
                rect: [0.0, grid_bottom, w as f32, 1.0],
                color: self.color4(rule),
            });
        }
        // Command-palette panel: opaque background (over the grid), input field, the
        // selected-row highlight, and rules. Pushed last so it covers grid cells.
        if let Some(p) = palette {
            let panel = self.color4(blend(self.theme.bg, self.theme.fg, 0.09));
            let inputbg = self.color4(blend(self.theme.bg, self.theme.fg, 0.16));
            let rule = self.color4(blend(self.theme.bg, self.theme.fg, 0.34));
            let wf = w as f32;
            bg_quads.push(QuadInstance { rect: [0.0, pal_top, wf, pal_bottom - pal_top], color: panel });
            bg_quads.push(QuadInstance { rect: [0.0, pal_top, wf, pal_rowh], color: inputbg });
            bg_quads.push(QuadInstance { rect: [0.0, pal_top + pal_rowh, wf, 1.0], color: rule });
            if !p.rows.is_empty() {
                let sel_y = pal_top + pal_rowh * (p.selected as f32 + 1.0);
                bg_quads.push(QuadInstance {
                    rect: [0.0, sel_y, wf, pal_rowh],
                    color: self.color4(self.theme.selection),
                });
            }
            bg_quads.push(QuadInstance { rect: [0.0, pal_bottom - 1.0, wf, 1.0], color: rule });
        }
        // Bottom panel (man/preview): an opaque panel with a header strip + top rule.
        if panel.is_some() {
            let body_bg = self.color4(blend(self.theme.bg, self.theme.fg, 0.07));
            let header = self.color4(blend(self.theme.bg, self.theme.fg, 0.16));
            let rule = self.color4(blend(self.theme.bg, self.theme.fg, 0.34));
            let wf = w as f32;
            bg_quads.push(QuadInstance { rect: [0.0, panel_top, wf, h as f32 - panel_top], color: body_bg });
            bg_quads.push(QuadInstance { rect: [0.0, panel_top, wf, panel_header_h], color: header });
            bg_quads.push(QuadInstance { rect: [0.0, panel_top, wf, 1.0], color: rule });
            bg_quads.push(QuadInstance { rect: [0.0, panel_top + panel_header_h, wf, 1.0], color: rule });
        }
        // Help overlay: an opaque top panel with a bottom rule (modal shortcut list).
        if help.is_some() {
            let body_bg = self.color4(blend(self.theme.bg, self.theme.fg, 0.09));
            let rule = self.color4(blend(self.theme.bg, self.theme.fg, 0.34));
            let wf = w as f32;
            bg_quads.push(QuadInstance { rect: [0.0, help_top, wf, help_bottom - help_top], color: body_bg });
            bg_quads.push(QuadInstance { rect: [0.0, help_bottom - 1.0, wf, 1.0], color: rule });
        }
        // AI centered card: a soft shadow, an accent border, the opaque card body, and a
        // header strip. Pushed after the grid cells so it sits on top; the grid text is
        // hole-punched around it (text-area bounds below) and its decorations suppressed.
        if let Some((cx, cy, cw, ch)) = ai_card {
            let shadow = self.color4a([0, 0, 0], 0.30);
            let border = self.color4(self.theme.cursor);
            let body_bg = self.color4(blend(self.theme.bg, self.theme.fg, 0.10));
            let header = self.color4(blend(self.theme.bg, self.theme.fg, 0.17));
            let rule = self.color4(blend(self.theme.bg, self.theme.fg, 0.30));
            bg_quads.push(QuadInstance { rect: [cx + 5.0, cy + 7.0, cw, ch], color: shadow });
            bg_quads.push(QuadInstance { rect: [cx - 1.5, cy - 1.5, cw + 3.0, ch + 3.0], color: border });
            bg_quads.push(QuadInstance { rect: [cx, cy, cw, ch], color: body_bg });
            bg_quads.push(QuadInstance { rect: [cx, cy, cw, ai_header_h], color: header });
            bg_quads.push(QuadInstance { rect: [cx, cy + ai_header_h, cw, 1.0], color: rule });
        }
        // du: an opaque cover over the grid, then the chart — a fill+border quad per
        // treemap box (area ∝ disk usage), or an annulus sector per ring segment (angle ∝
        // disk usage). Labels are added as text areas below; the grid text is suppressed.
        if let Some(du) = du {
            let cover = self.color4(blend(self.theme.bg, self.theme.fg, 0.04));
            bg_quads.push(QuadInstance { rect: [0.0, top, w as f32, h as f32 - top], color: cover });
            if du.rings && du.msg.is_none() {
                let muted = blend(self.theme.bg, self.theme.fg, 0.28);
                for (i, a) in du.arcs.iter().enumerate() {
                    // The hovered sector lifts toward the foreground so the readout in the
                    // strip is tied to something visible — the rings carry no cursor.
                    let base = a.color.unwrap_or(muted);
                    let rgb = if du.hover == Some(i) {
                        blend(base, self.theme.fg, 0.35)
                    } else {
                        base
                    };
                    arc_quads.push(ArcInstance {
                        rect: arc_bbox(a),
                        color: self.color4(rgb),
                        center: a.center,
                        radii: [a.r0, a.r1],
                        angles: [a.a0, a.a1],
                        _pad: [0.0, 0.0],
                    });
                }
                // A disc under the hub so the innermost ring reads as sitting on something.
                if let Some(&(c, r, _)) = du.hub {
                    arc_quads.push(ArcInstance {
                        rect: [c[0] - r - 1.0, c[1] - r - 1.0, 2.0 * r + 2.0, 2.0 * r + 2.0],
                        color: self.color4(blend(self.theme.bg, self.theme.fg, 0.12)),
                        center: c,
                        radii: [0.0, r],
                        angles: [0.0, std::f32::consts::TAU],
                        _pad: [0.0, 0.0],
                    });
                }
            }
            if !du.rings && du.msg.is_none() {
                let border = self.color4(self.theme.bg);
                for (i, b) in du.boxes.iter().enumerate() {
                    if b.rect[2] < 1.5 || b.rect[3] < 1.5 {
                        continue;
                    }
                    let base = if b.child.is_none() {
                        blend(self.theme.bg, self.theme.fg, 0.28) // muted remainder
                    } else {
                        DU_PALETTE[i % DU_PALETTE.len()]
                    };
                    // The marked cell lifts toward the foreground and takes a bright
                    // surround, so the path in the strip is tied to something visible —
                    // the treemap carries no cursor of its own.
                    let marked = du.hover == Some(i);
                    let fill =
                        self.color4(if marked { blend(base, self.theme.fg, 0.35) } else { base });
                    let edge = if marked { self.color4(self.theme.fg) } else { border };
                    bg_quads.push(QuadInstance { rect: b.rect, color: edge });
                    let ins = 1.5;
                    bg_quads.push(QuadInstance {
                        rect: [b.rect[0] + ins, b.rect[1] + ins, (b.rect[2] - 2.0 * ins).max(0.0), (b.rect[3] - 2.0 * ins).max(0.0)],
                        color: fill,
                    });
                }
            }
        }
        // IME preedit: an opaque cell-strip + underline at the cursor (text added below),
        // plus a bright caret bar at the IME cursor position within the composition.
        if let Some((text, r, c, caret)) = preedit {
            let n = text.chars().count().max(1) as f32;
            let x = PAD + c as f32 * self.cell_w;
            let y = top + r as f32 * self.line_h;
            let ww = n * self.cell_w;
            bg_quads.push(QuadInstance {
                rect: [x, y, ww, self.line_h],
                color: self.color4(blend(self.theme.bg, self.theme.cursor, 0.25)),
            });
            deco_quads.push(QuadInstance {
                rect: [x, y + self.line_h - 2.0, ww, 1.5],
                color: self.color4(self.theme.cursor),
            });
            deco_quads.push(QuadInstance {
                rect: [x + caret as f32 * self.cell_w, y, 2.0, self.line_h],
                color: self.color4(self.theme.fg),
            });
        }
        // Transient toast: a small opaque box in the bottom-right of the grid band with a
        // level-colored rule down its left edge. Floating — it covers grid cells rather
        // than reserving rows, so nothing reflows when it comes and goes.
        let toast_box = toast.map(|t| {
            let cells = t.text.chars().count();
            toast_rect(cells, self.cell_w, self.line_h, w as f32, top, grid_bottom)
        });
        if let (Some(t), Some([bx, by, bw, bh])) = (toast, toast_box) {
            let accent = match t.level {
                ToastLevel::Note => blend(self.theme.bg, self.theme.fg, 0.55),
                ToastLevel::Error => TOAST_WARN,
            };
            bg_quads.push(QuadInstance {
                rect: [bx, by, bw, bh],
                color: self.color4(blend(self.theme.bg, self.theme.fg, 0.16)),
            });
            deco_quads.push(QuadInstance { rect: [bx, by, 2.0, bh], color: self.color4(accent) });
        }
        // Folder badges: a dot after each git / Claude folder `ls` listed. In the arc pass, so
        // hidden here wherever something covers the grid text.
        if du.is_none() {
            for pane in panes {
                let (vp_y, clip_top, clip_bot) = pane_band(pane.y, pane.h, grid_top, grid_bottom);
                for &(r, c, badge) in &pane.snap.badges {
                    let x = pane.x + PAD + c as f32 * self.cell_w;
                    let y = vp_y + r as f32 * self.line_h;
                    let under_toast = toast_box.is_some_and(|[bx, by, bw, bh]| {
                        x + self.cell_w > bx && x < bx + bw && y + self.line_h > by && y < by + bh
                    });
                    if y < clip_top - 0.5 || y + self.line_h > clip_bot + 0.5 || hits_card(x, y) || under_toast {
                        continue;
                    }
                    let center = [x + self.cell_w * 0.5, y + self.line_h * 0.5];
                    let (radii, rgb) = badge_shape(badge, self.cell_w, &self.theme);
                    let r1 = radii[1] + 1.0;
                    arc_quads.push(ArcInstance {
                        rect: [center[0] - r1, center[1] - r1, 2.0 * r1, 2.0 * r1],
                        color: self.color4(rgb),
                        center,
                        radii,
                        angles: [0.0, std::f32::consts::TAU],
                        _pad: [0.0, 0.0],
                    });
                }
            }
        }
        // Visual bell: a bright border frame over everything (drawn in the deco pass).
        if bell {
            let (wf, hf, t) = (w as f32, h as f32, 3.0);
            let c = self.color4(self.theme.cursor);
            for rect in [
                [0.0, 0.0, wf, t],           // top
                [0.0, hf - t, wf, t],        // bottom
                [0.0, 0.0, t, hf],           // left
                [wf - t, 0.0, t, hf],        // right
            ] {
                deco_quads.push(QuadInstance { rect, color: c });
            }
        }

        // Foreground text as per-cell colored rich-text spans.
        let fam = family_of(&self.font_family);
        let base = Attrs::new().family(fam);
        // One reusable grid buffer per pane (grown lazily), each shaped from its snapshot.
        while self.pane_buffers.len() < panes.len() {
            let mut b = Buffer::new(&mut self.font_system, Metrics::new(self.grid_font_size, self.line_h));
            // A grid row is exactly one visual line — never let a long row (or a run of wide
            // glyphs) wrap onto a second line, which would shove text over the row below.
            b.set_wrap(Wrap::None);
            self.pane_buffers.push(b);
        }
        for (pi, pane) in panes.iter().enumerate() {
            let snap = pane.snap;
            let mut spans: Vec<(String, [u8; 3], bool, bool)> = Vec::new();
            // Only `Shaping::Advanced` does cosmic-text's per-glyph font fallback (Basic renders a
            // missing glyph as tofu), but Advanced also applies a coding font's ligatures. So a
            // pane uses Advanced when the user enabled ligatures, or when it actually contains a
            // fallback-prone character (CJK / emoji / math) that the primary font likely lacks;
            // otherwise it stays Basic, keeping the ligature-off default for ordinary text.
            let mut wants_fallback = false;
            for r in 0..snap.rows {
                for c in 0..snap.cols {
                    let cell = snap.cell(r, c);
                    // The spacer is the reserved right half of the wide char to its left; it carries
                    // no glyph, so drop it — emitting it (as a blank) would drift the row rightward
                    // and eventually push cells off the (non-wrapping) line.
                    if cell.spacer {
                        continue;
                    }
                    wants_fallback |= needs_fallback_shaping(cell.c);
                    let key = (cell.fg, cell.bold, cell.italic);
                    match spans.last_mut() {
                        Some((s, fg, b, i)) if (*fg, *b, *i) == key => s.push(cell.c),
                        _ => spans.push((cell.c.to_string(), cell.fg, cell.bold, cell.italic)),
                    }
                }
                spans.push(("\n".to_string(), DEFAULT_FG, false, false));
            }
            let shaping = if self.ligatures || wants_fallback { Shaping::Advanced } else { Shaping::Basic };
            let buf = &mut self.pane_buffers[pi];
            buf.set_size(Some(pane.w - 2.0 * PAD), Some(pane.h));
            buf.set_rich_text(
                spans.iter().map(|(s, fg, bold, italic)| {
                    let mut a = Attrs::new()
                        .family(fam)
                        .color(Color::rgb(fg[0], fg[1], fg[2]));
                    if *bold {
                        a = a.weight(Weight::BOLD);
                    }
                    if *italic {
                        a = a.style(Style::Italic);
                    }
                    (s.as_str(), a)
                }),
                &base,
                shaping,
                None,
            );
            buf.shape_until_scroll(&mut self.font_system, false);
        }
        // Shape the tab-bar labels + search text + palette rows (no-ops when hidden)
        // before borrowing the buffers to build text areas.
        self.shape_tab_labels(tabs, active, w);
        if let Some(p) = palette {
            self.shape_palette(p, w, pal_rowh);
        }
        if let Some(text) = search {
            let attrs = Attrs::new()
                .family(family_of(&self.font_family))
                .color(Color::rgb(self.theme.fg[0], self.theme.fg[1], self.theme.fg[2]));
            self.search_buffer.set_size(Some((w as f32 - 2.0 * PAD).max(1.0)), Some(SEARCH_H));
            self.search_buffer.set_rich_text([(text, attrs)], &Attrs::new(), Shaping::Advanced, None);
            self.search_buffer.shape_until_scroll(&mut self.font_system, false);
        }
        if let (Some(t), Some([_, _, bw, _])) = (toast, toast_box) {
            let col = match t.level {
                ToastLevel::Note => blend(self.theme.bg, self.theme.fg, 0.75),
                ToastLevel::Error => TOAST_WARN,
            };
            let attrs = Attrs::new()
                .family(family_of(&self.font_family))
                .color(Color::rgb(col[0], col[1], col[2]));
            self.toast_buffer.set_size(Some((bw - 18.0).max(1.0)), Some(self.line_h));
            self.toast_buffer.set_rich_text([(t.text, attrs)], &Attrs::new(), Shaping::Advanced, None);
            self.toast_buffer.shape_until_scroll(&mut self.font_system, false);
        }
        if let Some(pv) = panel {
            let fam = family_of(&self.font_family);
            let fg = self.theme.fg;
            let hi = self.theme.cursor;
            let width = (w as f32 - 2.0 * PAD).max(1.0);
            let body_h = (h as f32 - panel_top - panel_header_h).max(self.line_h);
            self.panel_title_buffer.set_size(Some(width), Some(panel_header_h));
            self.panel_title_buffer.set_rich_text(
                [(pv.title, Attrs::new().family(fam).color(Color::rgb(hi[0], hi[1], hi[2])))],
                &Attrs::new(),
                Shaping::Advanced,
                None,
            );
            self.panel_title_buffer.shape_until_scroll(&mut self.font_system, false);
            self.panel_body_buffer.set_size(Some(width), Some(body_h));
            // A plain body renders in one fg color; the AI overlay supplies colored
            // spans (highlighted command, muted hints) via `body_spans`.
            if let Some(spans) = pv.body_spans {
                self.panel_body_buffer.set_rich_text(
                    spans.iter().map(|(s, c, bold, italic)| {
                        let mut a = Attrs::new().family(fam).color(Color::rgb(c[0], c[1], c[2]));
                        if *bold {
                            a = a.weight(Weight::BOLD);
                        }
                        if *italic {
                            a = a.style(Style::Italic);
                        }
                        (s.as_str(), a)
                    }),
                    &Attrs::new(),
                    Shaping::Advanced,
                    None,
                );
            } else {
                self.panel_body_buffer.set_rich_text(
                    [(pv.body, Attrs::new().family(fam).color(Color::rgb(fg[0], fg[1], fg[2])))],
                    &Attrs::new(),
                    Shaping::Advanced,
                    None,
                );
            }
            self.panel_body_buffer.shape_until_scroll(&mut self.font_system, false);
        }
        if let Some(rows) = help {
            let fam = family_of(&self.font_family);
            let fg = self.theme.fg;
            let hi = self.theme.cursor;
            let width = (w as f32 - 2.0 * PAD).max(1.0);
            let height = (help_bottom - help_top).max(self.line_h);
            // Title (accent, bold) then a blank line, then "chord<pad>label" per row —
            // the chord in the accent color, the label in fg, aligned in the monospace.
            let wmax = rows.iter().map(|(c, _)| c.chars().count()).max().unwrap_or(0);
            let mut spans: Vec<(String, [u8; 3], bool)> = Vec::new();
            spans.push(("Keyboard shortcuts\n\n".to_string(), hi, true));
            for (chord, label) in rows {
                let pad = " ".repeat(wmax.saturating_sub(chord.chars().count()) + 3);
                spans.push((chord.clone(), hi, false));
                spans.push((format!("{pad}{label}\n"), fg, false));
            }
            let buf = &mut self.help_buffer;
            buf.set_size(Some(width), Some(height));
            buf.set_rich_text(
                spans.iter().map(|(s, c, bold)| {
                    let mut a = Attrs::new().family(fam).color(Color::rgb(c[0], c[1], c[2]));
                    if *bold {
                        a = a.weight(Weight::BOLD);
                    }
                    (s.as_str(), a)
                }),
                &Attrs::new(),
                Shaping::Advanced,
                None,
            );
            buf.shape_until_scroll(&mut self.font_system, false);
            // The ✕ close button, shaped into its own buffer for top-right placement.
            let muted = blend(self.theme.bg, self.theme.fg, 0.62);
            let close_attrs = Attrs::new().family(fam).color(Color::rgb(muted[0], muted[1], muted[2]));
            self.help_close_buffer.set_size(Some(HELP_CLOSE_W), Some(HELP_CLOSE_W));
            self.help_close_buffer.set_rich_text([("\u{2715}", close_attrs)], &Attrs::new(), Shaping::Advanced, None);
            self.help_close_buffer.shape_until_scroll(&mut self.font_system, false);
        }
        if let Some((text, _, _, _)) = preedit {
            let fg = self.theme.fg;
            let attrs = Attrs::new().family(family_of(&self.font_family)).color(Color::rgb(fg[0], fg[1], fg[2]));
            self.preedit_buffer.set_size(Some((w as f32).max(1.0)), Some(self.line_h));
            self.preedit_buffer.set_rich_text([(text, attrs)], &Attrs::new(), Shaping::Advanced, None);
            self.preedit_buffer.shape_until_scroll(&mut self.font_system, false);
        }

        self.viewport
            .update(&self.queue, Resolution { width: w, height: h });
        // Shape the treemap labels (mutates buffers) before the text areas borrow them.
        let du_labels = du.map(|d| self.shape_du(d, w, top)).unwrap_or_default();
        let mut text_areas: Vec<TextArea> = Vec::with_capacity(2 + tabs.len());
        // Grid text. Normally one clipped area; with the AI card open, the grid is split
        // into up to four regions tiling everything except the card rect (a rectangular
        // hole), so terminal text stays visible around the floating card.
        let gfg = Color::rgb(self.theme.fg[0], self.theme.fg[1], self.theme.fg[2]);
        // Grid text areas — one per pane, clipped to its column. The AI card's hole-punch
        // (grid text drawn in bands around the centered card) only applies to a single pane.
        if du.is_some() {
            // treemap covers the grid — draw no grid text
        } else if panes.len() == 1 {
            let px = panes[0].x;
            let bands: Vec<TextBounds> = match ai_card {
                Some((cx, cy, cw, ch)) => {
                    let (gt, gb) = (grid_top, grid_bottom);
                    let (bt, bb) = (cy.max(gt), (cy + ch).min(gb));
                    let mut v = Vec::with_capacity(4);
                    if cy > gt {
                        v.push(TextBounds { left: 0, top: gt as i32, right: w as i32, bottom: cy.min(gb) as i32 });
                    }
                    if cy + ch < gb {
                        v.push(TextBounds { left: 0, top: (cy + ch).max(gt) as i32, right: w as i32, bottom: gb as i32 });
                    }
                    if bt < bb {
                        if cx > 0.0 {
                            v.push(TextBounds { left: 0, top: bt as i32, right: cx as i32, bottom: bb as i32 });
                        }
                        v.push(TextBounds { left: (cx + cw) as i32, top: bt as i32, right: w as i32, bottom: bb as i32 });
                    }
                    v
                }
                None => vec![TextBounds { left: 0, top: grid_top as i32, right: w as i32, bottom: grid_bottom as i32 }],
            };
            for bounds in bands {
                text_areas.push(TextArea { buffer: &self.pane_buffers[0], left: px + PAD, top, scale: 1.0, bounds, default_color: gfg, custom_glyphs: &[] });
            }
        } else {
            for (pi, pane) in panes.iter().enumerate() {
                let (vp_y, ct, cb) = pane_band(pane.y, pane.h, grid_top, grid_bottom);
                text_areas.push(TextArea {
                    buffer: &self.pane_buffers[pi],
                    left: pane.x + PAD,
                    top: vp_y,
                    scale: 1.0,
                    bounds: TextBounds { left: pane.x as i32, top: ct as i32, right: (pane.x + pane.w) as i32, bottom: cb as i32 },
                    default_color: gfg,
                    custom_glyphs: &[],
                });
            }
        }
        if search.is_some() {
            let ltop = grid_bottom + ((SEARCH_H - self.line_h) / 2.0).max(0.0);
            text_areas.push(TextArea {
                buffer: &self.search_buffer,
                left: PAD,
                top: ltop,
                scale: 1.0,
                bounds: TextBounds { left: 0, top: grid_bottom as i32, right: w as i32, bottom: h as i32 },
                default_color: Color::rgb(self.theme.fg[0], self.theme.fg[1], self.theme.fg[2]),
                custom_glyphs: &[],
            });
        }
        if panel.is_some() {
            let fg = Color::rgb(self.theme.fg[0], self.theme.fg[1], self.theme.fg[2]);
            let title_top = panel_top + ((panel_header_h - self.line_h) / 2.0).max(0.0);
            text_areas.push(TextArea {
                buffer: &self.panel_title_buffer,
                left: PAD,
                top: title_top,
                scale: 1.0,
                bounds: TextBounds { left: 0, top: panel_top as i32, right: w as i32, bottom: (panel_top + panel_header_h) as i32 },
                default_color: fg,
                custom_glyphs: &[],
            });
            let body_top = panel_top + panel_header_h + 2.0;
            text_areas.push(TextArea {
                buffer: &self.panel_body_buffer,
                left: PAD,
                top: body_top,
                scale: 1.0,
                bounds: TextBounds { left: 0, top: body_top as i32, right: w as i32, bottom: h as i32 },
                default_color: fg,
                custom_glyphs: &[],
            });
        }
        if help.is_some() {
            let fg = Color::rgb(self.theme.fg[0], self.theme.fg[1], self.theme.fg[2]);
            text_areas.push(TextArea {
                buffer: &self.help_buffer,
                left: PAD + 8.0,
                top: help_top + 8.0,
                scale: 1.0,
                bounds: TextBounds { left: 0, top: help_top as i32, right: w as i32, bottom: help_bottom as i32 },
                default_color: fg,
                custom_glyphs: &[],
            });
            // The ✕ close button in the top-right corner.
            let cx = w as f32 - HELP_CLOSE_W - PAD;
            text_areas.push(TextArea {
                buffer: &self.help_close_buffer,
                left: cx,
                top: help_top + 6.0,
                scale: 1.0,
                bounds: TextBounds { left: cx as i32, top: help_top as i32, right: w as i32, bottom: (help_top + HELP_CLOSE_W + 6.0) as i32 },
                default_color: fg,
                custom_glyphs: &[],
            });
        }
        if let Some((cx, cy, cw, ch)) = ai_card {
            let fg = Color::rgb(self.theme.fg[0], self.theme.fg[1], self.theme.fg[2]);
            let lx = cx + ai_inner_pad;
            let right = (cx + cw) as i32;
            let title_top = cy + ((ai_header_h - self.line_h) / 2.0).max(0.0);
            text_areas.push(TextArea {
                buffer: &self.panel_title_buffer,
                left: lx,
                top: title_top,
                scale: 1.0,
                bounds: TextBounds { left: cx as i32, top: cy as i32, right, bottom: (cy + ai_header_h) as i32 },
                default_color: fg,
                custom_glyphs: &[],
            });
            let body_top = cy + ai_header_h + ai_inner_pad * 0.5;
            text_areas.push(TextArea {
                buffer: &self.panel_body_buffer,
                left: lx,
                top: body_top,
                scale: 1.0,
                bounds: TextBounds { left: cx as i32, top: body_top as i32, right, bottom: (cy + ch) as i32 },
                default_color: fg,
                custom_glyphs: &[],
            });
        }
        if du.is_some() {
            let fg = Color::rgb(self.theme.fg[0], self.theme.fg[1], self.theme.fg[2]);
            // Breadcrumb / status strip along the top of the overlay.
            text_areas.push(TextArea {
                buffer: &self.du_title_buffer,
                left: PAD,
                top: top + 2.0,
                scale: 1.0,
                bounds: TextBounds { left: 0, top: top as i32, right: w as i32, bottom: (top + self.line_h + 4.0) as i32 },
                default_color: fg,
                custom_glyphs: &[],
            });
            let label_col = Color::rgb(0xf2, 0xf4, 0xf7);
            for (idx, left, ltop, bounds) in &du_labels {
                text_areas.push(TextArea {
                    buffer: &self.du_buffers[*idx],
                    left: *left,
                    top: *ltop,
                    scale: 1.0,
                    bounds: *bounds,
                    default_color: label_col,
                    custom_glyphs: &[],
                });
            }
        }
        if let Some((_, r, c, _)) = preedit {
            let fg = Color::rgb(self.theme.fg[0], self.theme.fg[1], self.theme.fg[2]);
            let (x, y) = (PAD + c as f32 * self.cell_w, top + r as f32 * self.line_h);
            text_areas.push(TextArea {
                buffer: &self.preedit_buffer,
                left: x,
                top: y,
                scale: 1.0,
                bounds: TextBounds { left: x as i32, top: y as i32, right: w as i32, bottom: (y + self.line_h) as i32 },
                default_color: fg,
                custom_glyphs: &[],
            });
        }
        if let Some(p) = palette {
            let lpad = PAD + 8.0;
            let voff = ((pal_rowh - self.line_h) / 2.0).max(0.0);
            let fg = Color::rgb(self.theme.fg[0], self.theme.fg[1], self.theme.fg[2]);
            // Row 0 is the query line; rows 1.. are the results (buffer i+1).
            for (i, buf) in self.palette_buffers.iter().enumerate().take(p.rows.len() + 1) {
                let ry = pal_top + pal_rowh * i as f32;
                text_areas.push(TextArea {
                    buffer: buf,
                    left: lpad,
                    top: ry + voff,
                    scale: 1.0,
                    bounds: TextBounds {
                        left: 0,
                        top: ry as i32,
                        right: w as i32,
                        bottom: (ry + pal_rowh) as i32,
                    },
                    default_color: fg,
                    custom_glyphs: &[],
                });
            }
        }
        if tabs.len() > 1 {
            let tabw = tabs_area_w(w as f32) / tabs.len() as f32;
            let label_top = ((TAB_BAR_H - self.line_h) / 2.0).max(0.0);
            for (i, buf) in self.tab_buffers.iter().enumerate().take(tabs.len()) {
                let seg = i as f32 * tabw;
                text_areas.push(TextArea {
                    buffer: buf,
                    left: seg + 10.0,
                    top: label_top,
                    scale: 1.0,
                    bounds: TextBounds {
                        left: seg as i32,
                        top: 0,
                        right: (seg + tabw) as i32 - 4,
                        bottom: TAB_BAR_H as i32,
                    },
                    default_color: Color::rgb(self.theme.fg[0], self.theme.fg[1], self.theme.fg[2]),
                    custom_glyphs: &[],
                });
            }
        }
        if let (Some(t), Some([bx, by, bw, bh])) = (toast, toast_box) {
            let col = match t.level {
                ToastLevel::Note => blend(self.theme.bg, self.theme.fg, 0.75),
                ToastLevel::Error => TOAST_WARN,
            };
            text_areas.push(TextArea {
                buffer: &self.toast_buffer,
                left: bx + 10.0,
                top: by + ((bh - self.line_h) / 2.0).max(0.0),
                scale: 1.0,
                bounds: TextBounds {
                    left: bx as i32,
                    top: by as i32,
                    right: (bx + bw) as i32,
                    bottom: (by + bh) as i32,
                },
                default_color: Color::rgb(col[0], col[1], col[2]),
                custom_glyphs: &[],
            });
        }
        if let Err(e) = self.text_renderer.prepare(
            &self.device,
            &self.queue,
            &mut self.font_system,
            &mut self.atlas,
            &self.viewport,
            text_areas,
            &mut self.swash_cache,
        ) {
            eprintln!("glyphon prepare: {e:?}");
            return;
        }

        self.queue.write_buffer(
            &self.quad_uniform,
            0,
            bytemuck::bytes_of(&ScreenUniform { size: [w as f32, h as f32], _pad: [0.0, 0.0] }),
        );
        // Upload/evict image textures and build a one-rect vertex buffer per image.
        // Inline images track the focused pane's scroll state (per-session image layer).
        let fsnap = panes.iter().find(|p| p.focused).map(|p| p.snap).unwrap_or(panes[0].snap);
        let image_rects = self.sync_images(fsnap.offset, fsnap.history, top, w, h);
        let image_bufs: Vec<(u64, wgpu::Buffer, i32)> = image_rects
            .iter()
            .map(|(id, rect, z)| {
                let buf = self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("image-quad"),
                    contents: bytemuck::bytes_of(rect),
                    usage: wgpu::BufferUsages::VERTEX,
                });
                (*id, buf, *z)
            })
            .collect();
        // Kitty `z=` stacking: draw in ascending z (higher on top), and images with a
        // negative z go *under* the text (drawn before the glyph pass), the rest over it.
        let zs: Vec<i32> = image_bufs.iter().map(|(_, _, z)| *z).collect();
        let image_order = image_draw_order(&zs);
        let (under_text, over_text): (Vec<usize>, Vec<usize>) =
            image_order.into_iter().partition(|&i| zs[i] < 0);
        let mk_buf = |device: &wgpu::Device, quads: &[QuadInstance]| {
            (!quads.is_empty()).then(|| {
                device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("quad-instances"),
                    contents: bytemuck::cast_slice(quads),
                    usage: wgpu::BufferUsages::VERTEX,
                })
            })
        };
        let bg_buf = mk_buf(&self.device, &bg_quads);
        let deco_buf = mk_buf(&self.device, &deco_quads);
        let arc_buf = (!arc_quads.is_empty()).then(|| {
            self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("arc-instances"),
                contents: bytemuck::cast_slice(&arc_quads),
                usage: wgpu::BufferUsages::VERTEX,
            })
        });

        let bg = self.color4(self.theme.bg);
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("sampa-frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // Background clear at the configured opacity. Under a premultiplied
                        // surface, the color channels are scaled by alpha too.
                        load: wgpu::LoadOp::Clear({
                            let a = self.opacity as f64;
                            let s = if self.premultiplied { a } else { 1.0 };
                            wgpu::Color { r: bg[0] as f64 * s, g: bg[1] as f64 * s, b: bg[2] as f64 * s, a }
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if let Some(buf) = &bg_buf {
                pass.set_pipeline(&self.quad_pipeline);
                pass.set_bind_group(0, &self.quad_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..4, 0..bg_quads.len() as u32);
            }
            // `du` rings: over the overlay's cover, under the labels.
            if let Some(buf) = &arc_buf {
                pass.set_pipeline(&self.arc_pipeline);
                pass.set_bind_group(0, &self.quad_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..4, 0..arc_quads.len() as u32);
            }
            // Inline images composite scissored to the visible grid area so they never bleed
            // into the tab bar, palette dropdown, or search bar. A macro draws one z-ordered
            // batch: negative-z images go here (under the glyphs), the rest after decorations.
            let y0 = (grid_top as u32).min(h);
            let gh = ((grid_bottom - grid_top).max(0.0) as u32).min(h - y0);
            macro_rules! draw_images {
                ($order:expr) => {
                    if !$order.is_empty() && gh > 0 {
                        pass.set_scissor_rect(0, y0, w, gh);
                        pass.set_pipeline(&self.image_pipeline);
                        pass.set_bind_group(0, &self.quad_bind_group, &[]);
                        for &i in &$order {
                            let (id, buf, _) = &image_bufs[i];
                            if let Some((_, bind)) = self.image_textures.get(id) {
                                pass.set_bind_group(1, bind, &[]);
                                pass.set_vertex_buffer(0, buf.slice(..));
                                pass.draw(0..4, 0..1);
                            }
                        }
                    }
                };
            }
            draw_images!(under_text); // z < 0 — behind the text
            let _ = self
                .text_renderer
                .render(&self.atlas, &self.viewport, &mut pass);
            // Decorations paint over the glyphs.
            if let Some(buf) = &deco_buf {
                pass.set_pipeline(&self.quad_pipeline);
                pass.set_bind_group(0, &self.quad_bind_group, &[]);
                pass.set_vertex_buffer(0, buf.slice(..));
                pass.draw(0..4, 0..deco_quads.len() as u32);
            }
            draw_images!(over_text); // z >= 0 — on top of the text
        }
        self.queue.submit(std::iter::once(encoder.finish()));
        self.atlas.trim();
    }
}

/// The windowed target: a surface wrapping a `Renderer`.
struct Gfx {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    r: Renderer,
}

impl Gfx {
    #[allow(clippy::too_many_arguments)]
    async fn new(
        window: Arc<Window>,
        images: Arc<Mutex<ImageStore>>,
        theme: Theme,
        font_size: f32,
        font_family: String,
        cursor_style: CursorStyle,
        ligatures: bool,
        opacity: f32,
    ) -> Self {
        let size = window.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));
        let instance = wgpu::Instance::default();
        let surface = instance.create_surface(window).expect("create surface");
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                force_fallback_adapter: false,
                compatible_surface: Some(&surface),
                apply_limit_buckets: false,
            })
            .await
            .expect("request adapter");
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor::default())
            .await
            .expect("request device");
        let mut config = surface
            .get_default_config(&adapter, w, h)
            .expect("surface default config");
        // For a translucent background, pick an alpha-compositing surface mode the
        // platform supports (premultiplied preferred). If none, stay opaque.
        let caps = surface.get_capabilities(&adapter);
        let has = |m| caps.alpha_modes.contains(&m);
        let (opacity, premultiplied) = if opacity < 1.0 && has(wgpu::CompositeAlphaMode::PreMultiplied) {
            config.alpha_mode = wgpu::CompositeAlphaMode::PreMultiplied;
            (opacity, true)
        } else if opacity < 1.0 && has(wgpu::CompositeAlphaMode::PostMultiplied) {
            config.alpha_mode = wgpu::CompositeAlphaMode::PostMultiplied;
            (opacity, false)
        } else {
            (1.0, false) // no transparent mode available → opaque
        };
        let format = config.format;
        surface.configure(&device, &config);
        Gfx {
            surface,
            config,
            r: Renderer::new(
                device, queue, format, images, theme, font_size, font_family, cursor_style,
                ligatures, opacity, premultiplied,
            ),
        }
    }

    fn resize(&mut self, w: u32, h: u32) {
        self.config.width = w;
        self.config.height = h;
        self.surface.configure(&self.r.device, &self.config);
    }

    #[allow(clippy::too_many_arguments)]
    fn render(&mut self, panes: &[PaneRender], dividers: &[[f32; 4]], tabs: &[String], active: usize, search: Option<&str>, palette: Option<&PaletteView>, panel: Option<&PanelView>, help: Option<&[(String, String)]>, ai: Option<&AiCard>, du: Option<&DuView>, preedit: Option<(&str, usize, usize, usize)>, bell: bool, toast: Option<&ToastView>) {
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            _ => return,
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.r.paint(
            panes,
            dividers,
            &view,
            self.config.width,
            self.config.height,
            tabs,
            active,
            search,
            palette,
            panel,
            help,
            ai,
            du,
            preedit,
            bell,
            toast,
        );
        self.r.queue.present(frame);
    }

    /// Render the current frame to an offscreen texture at the window size and read it back
    /// as PNG bytes (for the screenshot-analysis feature). Uses the same `paint` path as
    /// `render`, minus the AI card, and the same COPY_SRC → mapped-buffer readback the CI
    /// `capture` uses. Returns `None` on any GPU/encode failure. Self-contained — no
    /// display-server capture, no extra process.
    #[allow(clippy::too_many_arguments)]
    fn paint_to_png(
        &mut self,
        panes: &[PaneRender],
        dividers: &[[f32; 4]],
        tabs: &[String],
        active: usize,
        search: Option<&str>,
        palette: Option<&PaletteView>,
        panel: Option<&PanelView>,
        help: Option<&[(String, String)]>,
        du: Option<&DuView>,
        preedit: Option<(&str, usize, usize, usize)>,
        bell: bool,
    ) -> Option<Vec<u8>> {
        let w = self.config.width.max(1);
        let h = self.config.height.max(1);
        let tex = self.r.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("analyze-capture"),
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.config.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        // Paint the terminal as-is (no AI card — it's showing "Analyzing…").
        self.r.paint(
            panes, dividers, &view, w, h, tabs, active, search, palette, panel, help, None, du, preedit,
            bell, None,
        );

        let bpr = (w * 4).div_ceil(256) * 256; // 256-byte row alignment
        let readback = self.r.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("analyze-readback"),
            size: (bpr * h) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self
            .r
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bpr),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        self.r.queue.submit(std::iter::once(enc.finish()));

        readback.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        self.r
            .device
            .poll(wgpu::PollType::Wait { submission_index: None, timeout: None })
            .ok();
        let data = readback.slice(..).get_mapped_range().ok()?;
        // Surface format may be BGRA; PNG wants RGBA, so swap R/B when needed.
        let bgra = matches!(
            self.config.format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for row in 0..h {
            let start = (row * bpr) as usize;
            let line = &data[start..start + (w * 4) as usize];
            if bgra {
                for px in line.chunks_exact(4) {
                    pixels.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                }
            } else {
                pixels.extend_from_slice(line);
            }
        }
        drop(data);
        readback.unmap();

        let img = image::RgbaImage::from_raw(w, h, pixels)?;
        let mut png = std::io::Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png).ok()?;
        Some(png.into_inner())
    }
}

/// Offscreen render of a color demo to a PNG. Proves the color/cursor pipeline
/// visually without a display server, and doubles as a CI screenshot test.
fn capture(path: &str) -> Result<()> {
    const DEMO: &[u8] = b"\x1b[31mRED \x1b[32mGREEN \x1b[33mYELLOW \x1b[34mBLUE \x1b[35mMAGENTA \x1b[36mCYAN\x1b[0m\r\n\x1b[1;91mBOLD-BRIGHT-RED\x1b[0m  \x1b[7mINVERSE\x1b[0m  \x1b[2mDIM\x1b[0m\r\n\x1b[38;2;255;140;0mTRUECOLOR-ORANGE\x1b[0m  \x1b[44;97m white-on-blue \x1b[0m\r\n\x1b[4mUNDERLINE\x1b[0m  \x1b[9mSTRIKETHROUGH\x1b[0m  \x1b]8;;https://example.com\x1b\\OSC8-LINK\x1b]8;;\x1b\\\r\nSEAM_OK color demo\r\n";
    let (cols, rows) = (64usize, 8usize);
    // Config-aware so the capture reflects the active theme/font (CI screenshot).
    let cfg = load_config();
    let theme = theme_from(&cfg.colors);

    let mut parser: Processor = Processor::new();
    let mut term = Term::new(TermConfig::default(), &TermSize::new(cols, rows), VoidListener);
    parser.advance(&mut term, &color_setup(&cfg.colors));
    parser.advance(&mut term, DEMO);
    // Demonstrate the selection highlight: select "RED GREEN YELLOW" on row 0.
    let mut sel = Selection::new(
        SelectionType::Simple,
        Point::new(Line(0), Column(0)),
        Side::Left,
    );
    sel.update(Point::new(Line(0), Column(15)), Side::Right);
    term.selection = Some(sel);
    let snap = build_snapshot(&term, &theme, cfg.cursor.style, true);

    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        force_fallback_adapter: false,
        compatible_surface: None,
        apply_limit_buckets: false,
    }))
    .expect("request adapter (headless)");
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            .expect("request device");
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    // A small gradient image, placed below the text, to exercise the image pipeline.
    let images = Arc::new(Mutex::new(ImageStore::default()));
    {
        let (iw, ih) = (72u32, 28u32);
        let mut rgba = Vec::with_capacity((iw * ih * 4) as usize);
        for y in 0..ih {
            for x in 0..iw {
                rgba.extend_from_slice(&[
                    (x * 255 / iw) as u8,
                    (y * 255 / ih) as u8,
                    140,
                    255,
                ]);
            }
        }
        images
            .lock()
            .unwrap()
            .add(pending_image(6, 0, 2, None, DecodedImage { width: iw, height: ih, rgba }));
    }
    // Optional sixel demo: SAMPA_CAPTURE_SIXEL=<file> rasterizes a real sixel into view.
    if let Ok(path) = std::env::var("SAMPA_CAPTURE_SIXEL") {
        if let Ok(bytes) = std::fs::read(&path) {
            let mut sc = SixelScanner::new();
            for (_, payload) in sc.feed(&bytes) {
                if let Some(img) = parse_sixel(&payload) {
                    images.lock().unwrap().add(pending_image(4, 0, 30, None, img));
                }
            }
        }
    }
    // Optional kitty demo: SAMPA_CAPTURE_KITTY=<file> decodes a real kitty APC into view.
    if let Ok(path) = std::env::var("SAMPA_CAPTURE_KITTY") {
        if let Ok(bytes) = std::fs::read(&path) {
            let mut sc = KittyScanner::new();
            for (_, (control, payload)) in sc.feed(&bytes) {
                if let Some(img) = parse_kitty(&control, &payload) {
                    images.lock().unwrap().add(pending_image(4, 0, 30, None, img));
                }
            }
        }
    }
    let mut r = Renderer::new(
        device,
        queue,
        format,
        images,
        theme,
        cfg.font.size.clamp(6.0, 72.0),
        primary_family(&cfg.font.family),
        cfg.cursor.style,
        std::env::var("SAMPA_CAPTURE_LIGATURES").is_ok() || cfg.font.ligatures,
        load_opacity(), // straight alpha into the capture texture (PNG alpha = opacity)
        false,
    );

    // Optional visual check of the tab bar: SAMPA_CAPTURE_TABS="zsh,vim,htop".
    let demo_tabs: Vec<String> = std::env::var("SAMPA_CAPTURE_TABS")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.split(',').map(|x| x.trim().to_string()).collect())
        .unwrap_or_default();
    let top = top_offset(demo_tabs.len());
    // Optional palette demo: SAMPA_CAPTURE_PALETTE="query,row1,row2,..." (row 0 selected).
    let demo_pal: Vec<String> = std::env::var("SAMPA_CAPTURE_PALETTE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.split(',').map(|x| x.trim().to_string()).collect())
        .unwrap_or_default();
    // Grow the capture so the dropdown (query row + result rows) isn't clipped.
    let pal_extra = if demo_pal.is_empty() {
        0.0
    } else {
        (r.line_h + 6.0) * demo_pal.len() as f32 + 12.0
    };
    // Optional bottom-panel demo: SAMPA_CAPTURE_MAN / SAMPA_CAPTURE_PREVIEW =
    // "cmd|line1|line2|..." (| separates lines); PREVIEW uses the preview header style.
    let is_preview = std::env::var("SAMPA_CAPTURE_PREVIEW").is_ok();
    let demo_man: Vec<String> = std::env::var("SAMPA_CAPTURE_PREVIEW")
        .or_else(|_| std::env::var("SAMPA_CAPTURE_MAN"))
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.split('|').map(str::to_string).collect())
        .unwrap_or_default();
    let man_extra = if demo_man.is_empty() {
        0.0
    } else {
        (r.line_h + 6.0) + (demo_man.len().saturating_sub(1)) as f32 * r.line_h + 12.0
    };
    // Optional help-overlay demo: SAMPA_CAPTURE_HELP=1 renders the shortcut list.
    let demo_help = std::env::var("SAMPA_CAPTURE_HELP")
        .is_ok()
        .then(|| Keybindings::load().help_rows());
    let help_extra = demo_help
        .as_ref()
        .map(|rows| (rows.len() as f32 + 3.0) * r.line_h + 12.0)
        .unwrap_or(0.0);

    let w = (PAD * 2.0 + cols as f32 * r.cell_w).ceil() as u32;
    let h = (top + PAD + rows as f32 * r.line_h + pal_extra + man_extra + help_extra).ceil() as u32;

    let tex = r.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("capture"),
        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    let demo_search = std::env::var("SAMPA_CAPTURE_SEARCH").ok().filter(|s| !s.is_empty());
    // Rank the demo rows against the demo query so highlighting shows in the capture.
    let demo_matches: Vec<PaletteMatch> = if demo_pal.len() > 1 {
        filter_commands(&demo_pal[1..], &demo_pal[0], PALETTE_MAX, |_| 0.0)
    } else {
        Vec::new()
    };
    let demo_palette = (!demo_pal.is_empty()).then(|| PaletteView {
        query: &demo_pal[0],
        rows: &demo_matches,
        selected: 0,
    });
    let man_title;
    let man_body;
    let demo_manview = if demo_man.is_empty() {
        None
    } else {
        man_title = if is_preview {
            format!("preview ✓ {}   ·  Ctrl+Shift+E hides", demo_man[0])
        } else {
            format!("man {}   1–{}/{}   ·  ↑/↓ PgUp/PgDn · Esc", demo_man[0], demo_man.len() - 1, demo_man.len() - 1)
        };
        man_body = demo_man[1..].join("\n");
        Some(PanelView { title: &man_title, body: &man_body, body_spans: None })
    };
    // `SAMPA_CAPTURE_TOAST=<text>` draws an error toast, for the screenshot harness.
    let demo_toast_text = std::env::var("SAMPA_CAPTURE_TOAST").ok();
    let demo_toast = demo_toast_text
        .as_deref()
        .map(|text| ToastView { text, level: ToastLevel::Error });
    r.paint(
        &[PaneRender { snap: &snap, x: 0.0, y: top_offset(1), w: w as f32, h: h as f32, focused: true, hovered_link: None }],
        &[],
        &view,
        w,
        h,
        &demo_tabs,
        1.min(demo_tabs.len().saturating_sub(1)),
        demo_search.as_deref(),
        demo_palette.as_ref(),
        demo_manview.as_ref(),
        demo_help.as_deref(),
        None, // ai card (not exercised by the capture path)
        None, // du treemap (not exercised by the capture path)
        std::env::var("SAMPA_CAPTURE_PREEDIT")
            .ok()
            .as_deref()
            .map(|t| (t, 6usize, 8usize, t.chars().count().min(2))),
        std::env::var("SAMPA_CAPTURE_BELL").is_ok(),
        demo_toast.as_ref(),
    );

    let bpr = (w * 4).div_ceil(256) * 256; // 256-byte row alignment
    let readback = r.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: (bpr * h) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = r
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    enc.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(bpr),
                rows_per_image: Some(h),
            },
        },
        wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
    );
    r.queue.submit(std::iter::once(enc.finish()));

    readback.slice(..).map_async(wgpu::MapMode::Read, |_| {});
    r.device
        .poll(wgpu::PollType::Wait { submission_index: None, timeout: None })
        .ok();
    let data = readback
        .slice(..)
        .get_mapped_range()
        .map_err(|e| anyhow::anyhow!("map readback: {e:?}"))?;

    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for row in 0..h {
        let start = (row * bpr) as usize;
        pixels.extend_from_slice(&data[start..start + (w * 4) as usize]);
    }
    image::RgbaImage::from_raw(w, h, pixels)
        .ok_or_else(|| anyhow::anyhow!("bad image buffer"))?
        .save(path)?;
    println!("wrote {path} ({w}x{h})");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(bytes: &[u8], cols: usize) -> (Term<VoidListener>,) {
        let mut parser: Processor = Processor::new();
        let mut term = Term::new(TermConfig::default(), &TermSize::new(cols, 2), VoidListener);
        parser.advance(&mut term, bytes);
        (term,)
    }
    fn fg_at(term: &Term<VoidListener>, c: usize) -> [u8; 3] {
        let colors = term.renderable_content().colors;
        resolve(term.grid()[Line(0)][Column(c)].fg, colors, DEFAULT_FG, false)
    }

    #[test]
    fn parser_writes_reach_the_grid() {
        let (term,) = drive(b"hi", 20);
        let grid = term.grid();
        let row0: String = (0..grid.columns()).map(|c| grid[Line(0)][Column(c)].c).collect();
        assert!(row0.starts_with("hi"), "grid row 0 was {row0:?}");
    }

    #[test]
    fn sgr_red_resolves_to_ansi_red() {
        let (term,) = drive(b"\x1b[31mX", 10);
        assert_eq!(fg_at(&term, 0), ANSI16[1]);
    }

    #[test]
    fn truecolor_resolves_exact() {
        let (term,) = drive(b"\x1b[38;2;10;20;30mX", 10);
        assert_eq!(fg_at(&term, 0), [10, 20, 30]);
    }

    #[test]
    fn indexed_256_uses_palette() {
        // 208 = orange in the 6x6x6 cube.
        let (term,) = drive(b"\x1b[38;5;208mX", 10);
        assert_eq!(fg_at(&term, 0), xterm256(208));
    }

    #[test]
    fn cjk_and_emoji_are_double_width() {
        // A CJK ideograph (一) and an emoji (🚀) are double-width: each fills one cell and
        // reserves the next as a spacer, so following text lands two columns over — the width
        // contract the renderer's column math and cursor placement rely on.
        for (wide, label) in [('一', "cjk"), ('🚀', "emoji")] {
            let (term,) = drive(format!("{wide}X").as_bytes(), 10);
            let g = term.grid();
            assert_eq!(g[Line(0)][Column(0)].c, wide, "{label}: wide char at col 0");
            assert!(g[Line(0)][Column(0)].flags.contains(Flags::WIDE_CHAR), "{label}: col 0 is WIDE_CHAR");
            assert!(
                g[Line(0)][Column(1)].flags.contains(Flags::WIDE_CHAR_SPACER),
                "{label}: col 1 is the wide-char spacer",
            );
            assert_eq!(g[Line(0)][Column(2)].c, 'X', "{label}: following text lands at col 2");
            // The snapshot carries the spacer flag so the renderer can drop that cell from the
            // shaped text (the wide glyph already spans both cells; emitting the spacer as a blank
            // would drift the row).
            let snap = build_snapshot(&term, &Theme::default(), CursorStyle::Block, false);
            assert!(snap.cell(0, 1).spacer, "{label}: snapshot marks col 1 as a spacer");
            assert!(!snap.cell(0, 0).spacer, "{label}: the wide char itself is not a spacer");
            assert!(!snap.cell(0, 2).spacer, "{label}: following text is not a spacer");
        }
    }

    #[test]
    fn snapshot_preserves_unicode() {
        // The grid → snapshot round-trip keeps accented / CJK / emoji glyphs intact (what the
        // a11y tree, search, and grid dumps read) — no mojibake, no dropped code points.
        let (term,) = drive("café 日本 🎉".as_bytes(), 20);
        let first = build_snapshot(&term, &Theme::default(), CursorStyle::Block, false)
            .to_text()
            .lines()
            .next()
            .unwrap()
            .to_string();
        for ch in ['é', '日', '本', '🎉'] {
            assert!(first.contains(ch), "snapshot dropped {ch:?}: {first:?}");
        }
    }

    #[test]
    fn inverse_swaps_fg_and_bg() {
        let (term,) = drive(b"\x1b[7mX", 10);
        let cell = cell_vis(&term.grid()[Line(0)][Column(0)], term.renderable_content().colors, false, false, SELECTION_BG);
        assert_eq!(cell.fg, DEFAULT_BG, "inverse fg should be default bg");
        assert_eq!(cell.bg, DEFAULT_FG, "inverse bg should be default fg");
    }

    #[test]
    fn cursor_cell_is_inverted() {
        let (term,) = drive(b"X", 10);
        let colors = term.renderable_content().colors;
        let plain = cell_vis(&term.grid()[Line(0)][Column(0)], colors, false, false, SELECTION_BG);
        let curs = cell_vis(&term.grid()[Line(0)][Column(0)], colors, true, false, SELECTION_BG);
        assert_eq!(curs.fg, plain.bg);
        assert_eq!(curs.bg, plain.fg);
    }

    fn tok(s: &str) -> Vec<char> {
        s.chars().map(|c| c.to_ascii_lowercase()).collect()
    }

    #[test]
    fn score_token_tiers_are_ordered() {
        let grep = tok("grep");
        // Exact beats prefix-substring beats boundary-substring beats plain substring.
        let exact = score_token(&tok("grep"), &grep).unwrap().0;
        let prefix = score_token(&tok("grepdiff"), &grep).unwrap().0;
        let boundary = score_token(&tok("git-grep"), &grep).unwrap().0;
        let plain = score_token(&tok("egrep"), &grep).unwrap().0;
        assert_eq!(exact, 1000);
        assert!(exact > prefix && prefix > boundary && boundary > plain, "{exact} {prefix} {boundary} {plain}");
        // Any substring match must beat any subsequence-only match (spec §4).
        let subseq = score_token(&tok("gxrxexp"), &grep).unwrap().0;
        assert!(plain > subseq, "substring {plain} must beat subsequence {subseq}");
        // Non-match excludes.
        assert!(score_token(&tok("ls"), &grep).is_none());
    }

    #[test]
    fn score_token_reports_hit_indices() {
        // Substring hit = the contiguous run.
        assert_eq!(score_token(&tok("egrep"), &tok("grep")).unwrap().1, vec![1, 2, 3, 4]);
        // Subsequence hit = the individual matched indices.
        assert_eq!(score_token(&tok("g_r_e_p"), &tok("grep")).unwrap().1, vec![0, 2, 4, 6]);
    }

    #[test]
    fn filter_ranks_grep_family_and_caps() {
        let all: Vec<String> = [
            "grep", "grepdiff", "git-grep", "egrep", "fgrep", "zgrep", "pgrep",
            "ls", "cat", "gv2ray-proxy-helper",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let out = filter_commands(&all, "grep", PALETTE_MAX, |_| 0.0);
        let names: Vec<&str> = out.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names[0], "grep", "exact match first: {names:?}");
        assert_eq!(names[1], "grepdiff", "prefix next: {names:?}");
        assert_eq!(names[2], "git-grep", "word-boundary next: {names:?}");
        // Substrings (egrep/fgrep/…) rank above the scattered subsequence match.
        let subseq_pos = names.iter().position(|n| *n == "gv2ray-proxy-helper").unwrap();
        let egrep_pos = names.iter().position(|n| *n == "egrep").unwrap();
        assert!(egrep_pos < subseq_pos, "substrings before subsequence: {names:?}");
        // Non-matches excluded.
        assert!(!names.contains(&"ls") && !names.contains(&"cat"));
    }

    #[test]
    fn filter_multi_token_is_and() {
        let all: Vec<String> = ["git-grep", "grep", "docker-compose", "docker", "git"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        // Both tokens must match; hits are the union.
        let out = filter_commands(&all, "git grep", PALETTE_MAX, |_| 0.0);
        assert_eq!(out.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), vec!["git-grep"]);
        assert_eq!(filter_commands(&all, "doc comp", PALETTE_MAX, |_| 0.0)[0].name, "docker-compose");
        // Empty query lists all with no hits.
        let empty = filter_commands(&all, "", PALETTE_MAX, |_| 0.0);
        assert_eq!(empty.len(), all.len());
        assert!(empty.iter().all(|m| m.hits.is_empty()));
        // Case-insensitive.
        assert_eq!(filter_commands(&all, "GREP", PALETTE_MAX, |_| 0.0)[0].name, "grep");
    }

    #[test]
    fn frecency_weights_recency_over_raw_count() {
        let now = 1_000_000u64;
        // Used once a minute ago (×4) beats used twice a week+ ago (×0.3).
        assert!(frecency_score(1, now - 60, now) > frecency_score(2, now - 700_000, now));
        // Same recency bucket → more uses ranks higher.
        assert!(frecency_score(5, now - 10, now) > frecency_score(1, now - 10, now));
        // Never-used is zero; a future timestamp clamps to "just now" (age 0), never negative.
        assert_eq!(frecency_score(0, now, now), 0.0);
        assert_eq!(frecency_score(3, now + 999, now), 3.0 * 4.0);
    }

    #[test]
    fn palette_frecency_orders_and_breaks_ties() {
        let all: Vec<String> = ["alpha", "beta", "grep", "gron"].iter().map(|s| s.to_string()).collect();
        let now = 1_000u64;
        let mut f = PaletteFrecency::default();
        f.bump("beta", now); // beta was picked → floats to the top of an empty query
        let frec = |c: &str| f.score(c, now);
        let empty = filter_commands(&all, "", PALETTE_MAX, frec);
        assert_eq!(empty[0].name, "beta");
        // The unused commands keep their input (alphabetical) order after it.
        assert_eq!(empty[1].name, "alpha");
        // With a query, fuzzy relevance stays primary: "gro" matches only "gron" regardless of
        // frecency; but between two equally-good matches, the used one wins the tie.
        let mut f2 = PaletteFrecency::default();
        f2.bump("gron", now);
        let out = filter_commands(&all, "gr", PALETTE_MAX, |c| f2.score(c, now));
        // both "grep" and "gron" match "gr" as a prefix (equal score) → the picked "gron" leads.
        assert_eq!(out[0].name, "gron");
    }

    #[test]
    fn palette_frecency_tsv_round_trips() {
        let dir = std::env::temp_dir().join(format!("sampa-frec-{}", std::process::id()));
        let path = dir.join("palette-frecency.tsv");
        let mut f = PaletteFrecency::default();
        f.bump("cargo", 111);
        f.bump("cargo", 222); // count 2, last 222
        f.bump("git", 150);
        f.save(&path);
        let loaded = PaletteFrecency::load(&path);
        assert_eq!(loaded.uses.get("cargo"), Some(&(2, 222)));
        assert_eq!(loaded.uses.get("git"), Some(&(1, 150)));
        // A missing file loads empty (fail-safe), never errors.
        assert!(PaletteFrecency::load(&dir.join("nope.tsv")).uses.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A preview refusal for a command that has a dedicated Ctrl+Shift+D view must name
    // that view rather than dead-end: `du` is off the read-only allowlist precisely
    // because the treemap supersedes it, so the gate's "no" has to say where to go.
    #[test]
    fn refused_commands_with_a_view_point_at_it() {
        assert_eq!(enhance_view_for("du"), Some("disk-usage treemap"));
        assert_eq!(enhance_view_for("ss"), Some("connections table"));
        assert_eq!(enhance_view_for("rm"), None);
        // The dispatch sees the same token `Action::EnhancePs` dispatches on.
        assert_eq!(
            enhance_view_for(first_command_token("sudo du -sh -- */ | sort -n")),
            Some("disk-usage treemap")
        );
        // Every command the EnhancePs match arm names has an entry here, so the two
        // tables can't drift apart silently.
        for cmd in ENHANCE_COMMANDS {
            assert!(enhance_view_for(cmd).is_some(), "{cmd} has no view name");
        }
    }

    // §17 exit criterion: a command previewed by the native build never mutates the
    // filesystem. Exercises the exact call `schedule_preview` makes (`run_preview` with
    // the session cwd), proving the authoritative gate is preserved through our wiring.
    #[test]
    fn preview_never_mutates_the_filesystem() {
        use sampa_preview::Preview;
        let dir = std::env::temp_dir().join(format!("sampa-native-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("do-not-delete.txt");
        std::fs::write(&victim, "precious").unwrap();
        let cwd = dir.to_str();

        for line in [
            "rm do-not-delete.txt",
            "rm -rf .",
            "mv do-not-delete.txt gone",
            "echo x > do-not-delete.txt",
            ": > do-not-delete.txt",
            "find . -delete",
            "ls && rm do-not-delete.txt",
        ] {
            let r = sampa_preview::run_preview(line, cwd);
            assert!(matches!(r, Preview::NotRun(_)), "{line:?} should be refused, got {r:?}");
            assert!(victim.exists(), "{line:?} deleted the file!");
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious", "{line:?} changed the file!");
        }
        // A read-only command does run, in the session cwd.
        match sampa_preview::run_preview("cat do-not-delete.txt", cwd) {
            Preview::Ran(out) => assert!(out.contains("precious"), "cat output: {out:?}"),
            other => panic!("cat should run, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_reports_cursor_for_any_style() {
        let mut parser: Processor = Processor::new();
        let mut term = Term::new(TermConfig::default(), &TermSize::new(10, 3), VoidListener);
        parser.advance(&mut term, b"ab"); // cursor now at row 0, col 2
        // The IME anchor (cursor_rc) is set for a block cursor too, where `cursor` is None.
        let block = build_snapshot(&term, &Theme::default(), CursorStyle::Block, true);
        assert_eq!(block.cursor, None, "block cursor is drawn by cell inversion");
        assert_eq!(block.cursor_rc, Some((0, 2)), "but the anchor position is still reported");
        // For a bar cursor both are set to the same cell.
        let bar = build_snapshot(&term, &Theme::default(), CursorStyle::Bar, true);
        assert_eq!(bar.cursor, Some((0, 2)));
        assert_eq!(bar.cursor_rc, Some((0, 2)));
        // Hidden cursor → no anchor.
        let off = build_snapshot(&term, &Theme::default(), CursorStyle::Block, false);
        assert_eq!(off.cursor_rc, None);
    }

    #[test]
    fn a11y_tree_exposes_terminal_text() {
        let up = a11y_tree("sampa — zsh", "line one\nline two\n");
        // Root window + terminal child, focus on the terminal.
        assert_eq!(up.nodes.len(), 2);
        assert_eq!(up.focus, A11Y_TERMINAL);
        assert_eq!(up.tree.as_ref().unwrap().root, A11Y_ROOT);
        let (rid, root) = &up.nodes[0];
        assert_eq!(*rid, A11Y_ROOT);
        assert_eq!(root.role(), AccessRole::Window);
        assert_eq!(root.label(), Some("sampa — zsh"));
        assert_eq!(root.children(), &[A11Y_TERMINAL]);
        let (tid, term) = &up.nodes[1];
        assert_eq!(*tid, A11Y_TERMINAL);
        assert_eq!(term.role(), AccessRole::Terminal);
        assert_eq!(term.value(), Some("line one\nline two\n")); // screen text is readable
    }

    fn b64(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn kitty_control_parsing() {
        assert_eq!(kitty_key("a=T,f=32,s=100", "f"), Some("32"));
        assert_eq!(kitty_key("a=T,f=32", "x"), None);
        assert_eq!(kitty_num("s=640,v=480", "v"), Some(480));
    }

    #[test]
    fn kitty_decodes_raw_rgba_and_rgb() {
        // f=32: two RGBA pixels (red, green), 2×1.
        let rgba = [255, 0, 0, 255, 0, 255, 0, 255];
        let img = parse_kitty("a=T,f=32,s=2,v=1", b64(&rgba).as_bytes()).unwrap();
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(img.rgba, rgba);
        // f=24: two RGB pixels → alpha filled to 255.
        let rgb = [10, 20, 30, 40, 50, 60];
        let img = parse_kitty("a=T,f=24,s=2,v=1", b64(&rgb).as_bytes()).unwrap();
        assert_eq!(img.rgba, [10, 20, 30, 255, 40, 50, 60, 255]);
    }

    #[test]
    fn kitty_requires_display_action_and_acks() {
        // `parse_kitty` gates on the display action: `a=t` (transmit-only) is not displayed…
        assert!(parse_kitty("a=t,f=32,s=1,v=1", b64(&[1, 2, 3, 4]).as_bytes()).is_none());
        // …but its payload still *decodes* (the feed loop stores it for a later `a=p`).
        assert!(decode_kitty_payload("a=t,f=32,s=1,v=1", b64(&[1, 2, 3, 4]).as_bytes()).is_some());
        // Ack carries the id; q=2 suppresses it.
        assert_eq!(kitty_response("a=T,i=7"), Some(b"\x1b_Gi=7;OK\x1b\\".to_vec()));
        assert_eq!(kitty_response("a=T,i=7,q=2"), None);
        assert_eq!(kitty_response("a=T"), None); // no id → no ack
    }

    #[test]
    fn kitty_scanner_reassembles_chunks() {
        let mut sc = KittyScanner::new();
        // First chunk (m=1) carries the control; the continuation (m=0) only more data.
        let mut out = sc.feed(b"\x1b_Ga=T,f=32,s=2,v=1,m=1;AAAA\x1b\\");
        assert!(out.is_empty(), "m=1 chunk is buffered, not emitted");
        out = sc.feed(b"\x1b_Gm=0;BBBB\x1b\\");
        assert_eq!(out.len(), 1);
        // Emitted at the final chunk's terminator offset (index past the closing ST).
        let (pos, (control, payload)) = &out[0];
        assert_eq!(*pos, "\x1b_Gm=0;BBBB\x1b\\".len());
        assert_eq!(control, "a=T,f=32,s=2,v=1,m=1");
        assert_eq!(payload, b"AAAABBBB"); // concatenated across chunks
    }

    /// A fresh `TermState` on an 80×24 grid, for driving `process_chunk` in tests.
    fn test_term_state() -> (TermState, std::sync::mpsc::Receiver<Reply>) {
        let (reply_tx, reply_rx) = channel::<Reply>();
        // The app receiver is dropped; `EventProxy` ignores send errors, so that's harmless.
        let (app_tx, _) = channel::<AppEvent>();
        let term = Term::new(
            TermConfig::default(),
            &TermSize::new(80, 24),
            EventProxy { reply_tx, app_tx },
        );
        let g = TermState {
            parser: Processor::new(),
            term,
            decrqcra: DecrqcraScanner::new(),
            image_scanner: ImageScanner::new(),
            sixel: SixelScanner::new(),
            kitty: KittyScanner::new(),
            kitty_images: std::collections::HashMap::new(),
            dcs: DcsScanner::new(),
            decrqm_shadow: std::collections::HashMap::new(),
            cmd_start: None,
            kitty_kbd_stack: Vec::new(),
        };
        (g, reply_rx)
    }

    #[test]
    fn two_images_in_one_write_anchor_independently() {
        // Regression for the pre-existing anchoring bug: two image placements in a single
        // PTY write, with a cursor move between them, must anchor at their own cursor points
        // — not both at the cursor left after the whole chunk was parsed (see PR #123).
        let (mut g, reply_rx) = test_term_state();
        // No image is ever placed relative to another here, so an empty store suffices.
        let img_store = Mutex::new(ImageStore::default());
        // Transmit-and-store two 1×1 RGBA images (i=1, i=2) so `a=p` can place them.
        let px = b64(&[1, 2, 3, 4]);
        let store = format!(
            "\x1b_Ga=t,f=32,s=1,v=1,i=1;{px}\x1b\\\x1b_Ga=t,f=32,s=1,v=1,i=2;{px}\x1b\\"
        );
        let stored = process_chunk(&mut g, store.as_bytes(), &reply_rx, &img_store);
        assert!(stored.image_adds.is_empty(), "a=t stores only, no placement");

        // One write: place i=1 at the home row, move the cursor to row 10 (1-indexed 11),
        // then place i=2. The cursor move between them must reach each placement.
        let place = "\x1b_Ga=p,i=1\x1b\\\x1b[11;1H\x1b_Ga=p,i=2\x1b\\";
        let out = process_chunk(&mut g, place.as_bytes(), &reply_rx, &img_store);
        assert_eq!(out.image_adds.len(), 2, "both images placed");
        assert_eq!(out.image_adds[0].anchor, 0, "first image anchors at the home row");
        assert_eq!(out.image_adds[1].anchor, 10, "second image anchors where the cursor moved");
        assert_ne!(
            out.image_adds[0].anchor, out.image_adds[1].anchor,
            "the cursor move between placements is honoured (not lost to whole-chunk parsing)"
        );
    }

    #[test]
    fn kitty_relative_placement_through_the_pump() {
        // Guards the *wiring*, not the arithmetic. `kitty_relative_placement` calls
        // `find_placement`/`place_kitty_relative` directly, so it stays green even when the
        // pump never dispatches on `P=` — which is exactly how the restructured pump lost
        // the relative path. This drives a relative placement through `process_chunk`.
        let (mut g, reply_rx) = test_term_state();
        let img_store = Mutex::new(ImageStore::default());
        let px = b64(&[1, 2, 3, 4]);
        let stored = format!(
            "\x1b_Ga=t,f=32,s=1,v=1,i=1;{px}\x1b\\\x1b_Ga=t,f=32,s=1,v=1,i=2;{px}\x1b\\"
        );
        process_chunk(&mut g, stored.as_bytes(), &reply_rx, &img_store);

        // One write: place the parent (i=1) at the cursor, then pin i=2 to it via P=1,H=3,V=2.
        // The parent is only ever in this write's *pending* adds, so this also covers
        // `find_placement`'s pending-before-store lookup from the pump's side.
        let place = "\x1b[6;5H\x1b_Ga=p,i=1\x1b\\\x1b_Ga=p,i=2,P=1,H=3,V=2\x1b\\";
        let out = process_chunk(&mut g, place.as_bytes(), &reply_rx, &img_store);
        assert_eq!(out.image_adds.len(), 2, "parent and child both placed");
        let (parent, child) = (&out.image_adds[0], &out.image_adds[1]);
        assert_eq!(child.anchor, parent.anchor + 2, "V=2 offsets the child down from the parent");
        assert_eq!(child.col, parent.col + 3, "H=3 offsets the child right of the parent");
        assert_eq!(child.base_history, parent.base_history, "child rides with the parent");
    }

    #[test]
    fn image_row_rides_with_content() {
        // Inserted at screen row 5 with no scrollback, viewed at the bottom (offset 0).
        assert_eq!(image_row(5, 0, 0, 0), 5);
        // 3 lines of output scrolled in (history grew 0→3): the image rides up to row 2.
        assert_eq!(image_row(5, 0, 3, 0), 2);
        // Scrolling the view up 4 lines into history brings it back down.
        assert_eq!(image_row(5, 0, 3, 4), 6);
        // Enough new output pushes it off the top (negative row → not drawn).
        assert_eq!(image_row(5, 0, 10, 0), -5);
        // Inserted when scrollback already had 8 lines: only *later* growth moves it.
        assert_eq!(image_row(2, 8, 8, 0), 2);
        assert_eq!(image_row(2, 8, 11, 0), -1);
    }

    #[test]
    fn image_display_size_scales_by_cells() {
        // 100×50 source; cell metrics 10 wide × 20 tall.
        let native = (100u32, 50u32);
        // Neither c nor r → natural pixels.
        assert_eq!(image_display_size(native, None, None, 10.0, 20.0), (100.0, 50.0));
        // Both → exact cell box (c*cell_w × r*line_h), ignoring aspect.
        assert_eq!(image_display_size(native, Some(6), Some(3), 10.0, 20.0), (60.0, 60.0));
        // c only → width fixed, height by source aspect (60 * 50/100 = 30).
        assert_eq!(image_display_size(native, Some(6), None, 10.0, 20.0), (60.0, 30.0));
        // r only → height fixed, width by source aspect (40 * 100/50 = 80).
        assert_eq!(image_display_size(native, None, Some(2), 10.0, 20.0), (80.0, 40.0));
    }

    #[test]
    fn kitty_z_index_parse_and_order() {
        // `z=` is signed (negative = under the text); other controls stay unsigned.
        assert_eq!(kitty_inum("a=T,z=5", "z"), Some(5));
        assert_eq!(kitty_inum("a=T,z=-3", "z"), Some(-3));
        assert_eq!(kitty_inum("a=T,f=32", "z"), None);

        // Draw order: ascending z (higher on top); equal z keeps insertion order.
        //             index:  0  1  2  3
        let zs = [0i32, -1, 5, 0];
        assert_eq!(image_draw_order(&zs), vec![1, 0, 3, 2]);
        // Empty / single are trivial.
        assert_eq!(image_draw_order(&[]), Vec::<usize>::new());
        assert_eq!(image_draw_order(&[7]), vec![0]);
    }

    #[test]
    fn kitty_relative_placement() {
        let px = || DecodedImage { width: 2, height: 2, rgba: vec![0u8; 16] };
        // Parent (kitty id 1) placed at anchor row 5, col 10, over 2 lines of scrollback.
        let store = Mutex::new(ImageStore::default());
        store.lock().unwrap().add(PendingImage {
            anchor: 5, base_history: 2, col: 10, kitty_id: Some(1),
            disp_cols: None, disp_rows: None, z: 0, img: px(),
        });

        // A child placed relative to it (P=1) is offset by H/V cells and rides with the
        // parent's content (shares base_history), without reserving rows of its own.
        let parent = find_placement(1, &[], &store).expect("parent found in store");
        assert_eq!((parent.anchor, parent.col, parent.base_history), (5, 10, 2));
        let mut adds = Vec::new();
        place_kitty_relative(&mut adds, Some(2), None, None, 3, parent, 2, -1, px());
        let c = &adds[0];
        assert_eq!((c.anchor, c.col, c.base_history, c.z), (4, 12, 2, 3)); // V=-1, H=+2

        // A parent placed earlier in the *same* write (pending adds) is found before the store.
        let pending = vec![PendingImage {
            anchor: 9, base_history: 0, col: 4, kitty_id: Some(1),
            disp_cols: None, disp_rows: None, z: 0, img: px(),
        }];
        assert_eq!(find_placement(1, &pending, &store).unwrap().anchor, 9);
        // An unknown parent id → None (caller falls back to a normal cursor placement).
        assert!(find_placement(99, &[], &store).is_none());
    }

    #[test]
    fn kitty_delete_removes_images() {
        let px = || DecodedImage { width: 2, height: 2, rgba: vec![0u8; 16] };
        let mut store = ImageStore::default();
        store.add(pending_image(0, 0, 0, Some(7), px()));
        store.add(pending_image(0, 0, 0, Some(9), px()));
        store.add(pending_image(0, 0, 0, None, px())); // e.g. a sixel / OSC-1337 image
        assert_eq!(store.images.len(), 3);

        // Delete-by-id (d=i, i=7) removes only that placement.
        assert!(store.delete_kitty("a=d,d=i,i=7"));
        assert_eq!(store.images.len(), 2);
        assert!(store.images.iter().all(|im| im.kitty_id != Some(7)));

        // A no-match id delete changes nothing.
        assert!(!store.delete_kitty("a=d,d=i,i=999"));
        assert_eq!(store.images.len(), 2);

        // Delete-all (d absent defaults to `a`) clears everything, including non-kitty images.
        assert!(store.delete_kitty("a=d"));
        assert!(store.images.is_empty());

        // Deleting from an empty store reports no change.
        assert!(!store.delete_kitty("a=d,d=a"));

        // `a=d` is not mistaken for an image transmission.
        assert!(parse_kitty("a=d,d=a", &[]).is_none());
    }

    #[test]
    fn sixel_parses_pixels_and_color() {
        // "#1;2;100;0;0" defines register 1 = red; "@" = 0x40 → bits: 0x40-0x3f = 1 →
        // only bit 0 set → one lit pixel at the top of the band. Two "@" → a 2×1 image.
        let img = parse_sixel(b"0;0;0q#1;2;100;0;0@@").expect("valid sixel");
        assert_eq!((img.width, img.height), (2, 1));
        // Pixel (0,0) is red, opaque.
        assert_eq!(&img.rgba[0..4], &[255, 0, 0, 255]);
        assert_eq!(&img.rgba[4..8], &[255, 0, 0, 255]);
    }

    #[test]
    fn sixel_rle_newline_and_bits() {
        // "!3~" repeats 0x7e (all 6 bits) three times → a 3-wide, 6-tall column;
        // "-" drops a band; "@" lights the top pixel of the new band at x=0.
        let img = parse_sixel(b"q#0;2;0;100;0!3~-@").expect("valid sixel");
        assert_eq!(img.width, 3);
        assert_eq!(img.height, 7); // 6 (first band) + 1 (second band, row 6)
        // Column 0, all six rows lit (green) in the first band.
        for y in 0..6 {
            let idx = ((y * 3) * 4) as usize;
            assert_eq!(&img.rgba[idx..idx + 4], &[0, 255, 0, 255], "row {y}");
        }
        // The new-band pixel is at (0, 6).
        assert_eq!(&img.rgba[((6 * 3) * 4) as usize..][..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn sixel_rejects_non_sixel_dcs() {
        // DECRQSS `$q…` has a non-numeric param before `q` → not a sixel.
        assert!(parse_sixel(b"$q\"p").is_none());
        // No lit pixels → nothing to show.
        assert!(parse_sixel(b"q").is_none());
    }

    #[test]
    fn sixel_scanner_extracts_dcs_payload() {
        let mut sc = SixelScanner::new();
        // ESC P q <data> ESC \
        let out = sc.feed(b"\x1bPq#1~\x1b\\");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "\x1bPq#1~\x1b\\".len()); // offset past the closing ST
        assert_eq!(out[0].1, b"q#1~");
        // And the extracted payload rasterizes.
        assert!(parse_sixel(&out[0].1).is_some());
    }

    #[test]
    fn chord_prettifying() {
        // Only the final token maps; modifiers/letters/digits stay (spec §4).
        assert_eq!(prettify_chord("Ctrl+Shift+Slash"), "Ctrl+Shift+?");
        assert_eq!(prettify_chord("Ctrl+Equal"), "Ctrl+=");
        assert_eq!(prettify_chord("Ctrl+Minus"), "Ctrl+−");
        assert_eq!(prettify_chord("Ctrl+Shift+Right"), "Ctrl+Shift+→");
        assert_eq!(prettify_chord("Ctrl+Shift+Tab"), "Ctrl+Shift+Tab"); // unknown → verbatim
        assert_eq!(prettify_chord("Ctrl+Shift+T"), "Ctrl+Shift+T");
    }

    /// A Keybindings built straight from ACTIONS defaults (no config file).
    fn default_keys() -> Keybindings {
        let map = ACTIONS
            .iter()
            .map(|(a, _, _, def)| (*a, def.to_string(), parse_chord(def)))
            .collect();
        Keybindings { map }
    }

    #[test]
    fn help_rows_are_complete_and_prettified() {
        let rows = default_keys().help_rows();
        let by_label = |lbl: &str| rows.iter().find(|(_, l)| l == lbl).map(|(c, _)| c.clone());
        // §3a actions + §3b fixed (Paste + 2 scroll + Esc).
        assert_eq!(rows.len(), (ACTIONS.len() - 1) + 4);
        assert_eq!(by_label("This help").as_deref(), Some("Ctrl+Shift+?")); // prettified
        assert_eq!(by_label("New tab").as_deref(), Some("Ctrl+Shift+T"));
        assert_eq!(by_label("Zoom out").as_deref(), Some("Ctrl+−"));
        assert_eq!(by_label("Paste").as_deref(), Some("Ctrl+Shift+V")); // fixed row present
        assert_eq!(by_label("Close this help, an overlay, or a panel").as_deref(), Some("Esc"));
        assert!(rows.iter().all(|(c, _)| !c.is_empty())); // spec §5
    }

    // `sampa2 help`: every shortcut the overlay lists is in the printed guide too, with the
    // guide's own wording for the help/Esc rows, plus the enhance-view table and config path.
    #[test]
    fn usage_guide_lists_shortcuts_views_and_config() {
        let keys = default_keys();
        let path = std::path::Path::new("/home/u/.config/sampa2/config.toml");
        let g = usage_guide(&keys, Some((path, false)), false);
        for (chord, label) in keys.shortcut_rows("Show the shortcut overlay", "Close an overlay or panel") {
            assert!(g.contains(&chord) && g.contains(&label), "guide misses {chord} {label}");
        }
        assert!(g.contains("Show the shortcut overlay"));
        assert!(!g.contains("This help"));
        for cmd in ENHANCE_COMMANDS {
            assert!(g.contains(enhance_view_for(cmd).unwrap()), "guide misses the {cmd} view");
        }
        assert!(g.contains("ENHANCE VIEWS — Ctrl+Shift+D"));
        assert!(g.contains("/home/u/.config/sampa2/config.toml (not created yet)"));
        for (_, key, _, _) in ACTIONS {
            assert!(g.contains(key), "guide misses bindable action {key}");
        }
        assert!(!g.contains('\x1b')); // plain when not styled
        assert!(g.lines().all(|l| l.chars().count() <= 80), "a guide line is too wide");
        assert!(usage_guide(&keys, None, true).contains("\x1b[1mKEYBOARD SHORTCUTS\x1b[0m"));
    }

    // A rebind shows in the guide (it reads the live keybindings, not the defaults), and an
    // unbound action reads as "(unbound)" rather than a blank.
    #[test]
    fn usage_guide_follows_rebinds() {
        let mut ov = std::collections::HashMap::new();
        ov.insert("enhance_ps".to_string(), "Ctrl+Shift+K".to_string());
        ov.insert("ai".to_string(), String::new());
        let g = usage_guide(&Keybindings::from_overrides(&ov), None, false);
        assert!(g.contains("ENHANCE VIEWS — Ctrl+Shift+K"));
        assert!(g.contains("AI ((unbound),"));
    }

    // The startup hint lands at the top of a fresh grid as two aligned rows and the
    // version, and leaves the cursor at column 0 after a blank line — where the shell's
    // first prompt then prints.
    // Its `\r\n` matters: a bare `\n` in the grid moves down without returning to column 0.
    #[test]
    fn startup_hint_fills_the_top_rows_and_leaves_the_prompt_below() {
        let (mut g, _rx) = test_term_state();
        g.parser.advance(&mut g.term, startup_hint().as_bytes());
        let row = |l: i32| -> String {
            (0..80).map(|c| g.term.grid()[Line(l)][Column(c)].c).collect::<String>().trim_end().to_string()
        };
        assert_eq!(row(0), "  sampa2 --help  Command-line options");
        assert_eq!(row(1), "  sampa2 help    How to use this terminal");
        assert_eq!(row(2), format!("  sampa2 {}", env!("CARGO_PKG_VERSION")));
        assert_eq!(row(3), "");
        let cur = g.term.renderable_content().cursor.point;
        assert_eq!((cur.line, cur.column), (Line(4), Column(0)));
    }

    #[test]
    fn chord_parse_and_normalize_round_trip() {
        // Parse produces a normalized token that matches the event normalization.
        assert_eq!(parse_chord("Ctrl+Shift+T"), Some(Chord { ctrl: true, shift: true, alt: false, key: "T".into() }));
        assert_eq!(parse_chord("Ctrl+Equal").unwrap().key, "Equal");
        assert!(parse_chord("").is_none());
        assert!(parse_chord("Ctrl+").is_none());
        assert!(parse_chord("Ctrl+A+B").is_none()); // two keys
        // Shifted symbols fold to the base token so Shift is the only distinguishing bit.
        assert_eq!(normalize_key(&Key::Character("?".into())).as_deref(), Some("Slash"));
        assert_eq!(normalize_key(&Key::Character("/".into())).as_deref(), Some("Slash"));
        assert_eq!(normalize_key(&Key::Character("t".into())).as_deref(), Some("T"));
        assert_eq!(normalize_key(&Key::Named(NamedKey::Tab)).as_deref(), Some("Tab"));
    }

    #[test]
    fn keybinding_diagnostics_flag_bad_entries() {
        use std::collections::HashMap;
        let mk = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        // A clean override (known action, parseable chord) → no diagnostics.
        assert!(keybinding_diagnostics(&mk(&[("paste", "Ctrl+Alt+V")])).is_empty());
        // An unknown action key is reported (it would otherwise be silently ignored).
        let d = keybinding_diagnostics(&mk(&[("pastte", "Ctrl+V")]));
        assert_eq!(d.len(), 1);
        assert!(d[0].contains("unknown action 'pastte'"));
        // A known action with an unparseable chord is reported (it would be left unbound).
        let d = keybinding_diagnostics(&mk(&[("copy", "Ctrl+Shft+C")]));
        assert_eq!(d.len(), 1);
        assert!(d[0].contains("copy") && d[0].contains("invalid chord 'Ctrl+Shft+C'"));
        // A bare token is a valid (modifier-less) chord — not flagged.
        assert!(keybinding_diagnostics(&mk(&[("copy", "bogus")])).is_empty());
        // Multiple problems come back sorted by action key for a stable order.
        let d = keybinding_diagnostics(&mk(&[("zzz", "Ctrl+A"), ("copy", "Ctrl+A+B")]));
        assert_eq!(d.len(), 2);
        assert!(d[0].contains("copy") && d[1].contains("zzz"));
    }

    #[test]
    fn action_for_matches_events() {
        let keys = default_keys();
        let ctrl_shift = ModifiersState::CONTROL | ModifiersState::SHIFT;
        // Ctrl+Shift+T (char arrives uppercased) → NewTab.
        assert_eq!(keys.action_for(&Key::Character("T".into()), ctrl_shift), Some(Action::NewTab));
        // Ctrl+Shift+/ yields "?" → Help.
        assert_eq!(keys.action_for(&Key::Character("?".into()), ctrl_shift), Some(Action::Help));
        // Ctrl+= (no shift) → ZoomIn; adding Shift breaks the match (strict modifiers).
        assert_eq!(keys.action_for(&Key::Character("=".into()), ModifiersState::CONTROL), Some(Action::ZoomIn));
        assert_eq!(keys.action_for(&Key::Character("+".into()), ctrl_shift), None);
        // A bare letter isn't an action (goes to the PTY).
        assert_eq!(keys.action_for(&Key::Character("t".into()), ModifiersState::empty()), None);
    }

    #[test]
    fn rebinding_changes_trigger_and_help_row() {
        // Spec §6: rebinding `help` changes both the match and the displayed chord.
        let mut keys = default_keys();
        for e in keys.map.iter_mut() {
            if e.0 == Action::Help {
                e.1 = "Ctrl+Shift+H".to_string();
                e.2 = parse_chord("Ctrl+Shift+H");
            }
        }
        let ctrl_shift = ModifiersState::CONTROL | ModifiersState::SHIFT;
        // New chord fires; old one no longer does.
        assert_eq!(keys.action_for(&Key::Character("H".into()), ctrl_shift), Some(Action::Help));
        assert_eq!(keys.action_for(&Key::Character("?".into()), ctrl_shift), None);
        // Help row reflects the rebind.
        let help_row = keys.help_rows().into_iter().find(|(_, l)| l == "This help").unwrap();
        assert_eq!(help_row.0, "Ctrl+Shift+H");
    }

    #[test]
    fn native_opacity_key_parsed_and_stripped() {
        let cfg = "opacity = 0.80  # background transparency\n[font]\nsize = 12.0\n";
        // The native key is read...
        assert_eq!(parse_opacity(cfg), Some(0.80));
        assert_eq!(parse_opacity("[font]\nsize = 12.0\n"), None); // absent
        // ...and stripped so the strict sampa-config parse accepts the rest.
        let stripped = strip_native_keys(cfg);
        assert!(!stripped.contains("opacity"));
        assert!(sampa_config::Config::from_toml(&stripped).is_ok());
        // With the key left in, the strict parse would reject it (deny_unknown_fields).
        assert!(sampa_config::Config::from_toml(cfg).is_err());
    }

    #[test]
    fn folder_badges_key_parsed_and_stripped() {
        assert_eq!(parse_folder_badges("folder_badges = false # off\n[font]\n"), Some(false));
        assert_eq!(parse_folder_badges("  folder_badges=true"), Some(true));
        for other in ["", "# folder_badges = false", "folder_badges = maybe", "folder_badges_x = false"] {
            assert_eq!(parse_folder_badges(other), None, "{other:?}");
        }
        let cfg = "opacity = 0.8\nfolder_badges = false\n[font]\nsize = 12.0\n";
        assert!(sampa_config::Config::from_toml(&strip_native_keys(cfg)).is_ok());
        assert!(sampa_config::Config::from_toml("folder_badges = false\n").is_err());
    }

    #[test]
    fn preedit_caret_position() {
        // Byte range start → char count before it (ASCII: byte == char).
        assert_eq!(preedit_caret_cells("hello", Some((3, 3))), 3);
        assert_eq!(preedit_caret_cells("hello", Some((0, 0))), 0);
        // No range → caret at the end of the composition.
        assert_eq!(preedit_caret_cells("hello", None), 5);
        // Multi-byte: 'あ' is 3 bytes; a start of 3 is 1 char in.
        assert_eq!(preedit_caret_cells("あい", Some((3, 3))), 1);
        // Out-of-range start is clamped (never panics on a byte boundary).
        assert_eq!(preedit_caret_cells("hi", Some((99, 99))), 2);
    }

    #[test]
    fn man_command_token() {
        assert_eq!(first_command_token("grep -rn foo"), "grep");
        assert_eq!(first_command_token("  ls  "), "ls");
        assert_eq!(first_command_token("sudo apt update"), "apt"); // skip sudo
        assert_eq!(first_command_token("command ls"), "ls");
        assert_eq!(first_command_token("\\ls -a"), "ls"); // skip a leading backslash escape
        assert_eq!(first_command_token(""), "");
        assert_eq!(first_command_token("sudo"), ""); // sudo with nothing after
    }

    #[test]
    fn gh_subcommands_extracts_drill_path() {
        let empty: Vec<String> = vec![];
        assert_eq!(gh_subcommands("gh"), empty); // top level
        assert_eq!(gh_subcommands("gh repo"), vec!["repo"]);
        assert_eq!(gh_subcommands("gh repo view --web"), vec!["repo", "view"]); // stop at flag
        assert_eq!(gh_subcommands("gh pr list -s open"), vec!["pr", "list"]);
        assert_eq!(gh_subcommands("gh --help"), empty); // flag immediately after gh
        assert_eq!(gh_subcommands("sudo gh repo"), vec!["repo"]); // skip a sudo prefix
        assert_eq!(gh_subcommands("ls -la"), empty); // not gh at all
    }

    #[test]
    fn gh_cheatsheet_formats_and_aligns() {
        let gc = |n: &str, d: &str, s: &str| GhCommand {
            name: n.into(),
            desc: d.into(),
            section: s.into(),
        };
        let cmds = vec![
            gc("auth", "Authenticate", "CORE"),
            gc("pr", "Manage pull requests", "CORE"),
            gc("actions", "Learn about Actions", "GITHUB ACTIONS"),
        ];
        let lines = gh_cheatsheet_lines(&cmds);
        // Section header, then rows padded to the widest name ("actions" = 7).
        assert_eq!(lines[0], "CORE COMMANDS");
        assert_eq!(lines[1], "  auth     Authenticate");
        assert_eq!(lines[2], "  pr       Manage pull requests");
        // A blank line separates sections, and the next header renders.
        assert!(lines.iter().any(|l| l.is_empty()));
        assert!(lines.iter().any(|l| l == "GITHUB ACTIONS COMMANDS"));
        assert!(gh_cheatsheet_lines(&[]).is_empty());
    }

    #[test]
    fn cargo_subcommand_path_and_cheatsheet() {
        // The drill path is generic over the program token.
        assert_eq!(subcommand_path("cargo", "cargo"), Vec::<String>::new());
        assert_eq!(subcommand_path("cargo build --release", "cargo"), vec!["build"]);
        assert_eq!(subcommand_path("cargo", "gh"), Vec::<String>::new()); // wrong program
        // The cargo cheat-sheet is flat: a single COMMANDS header, then aligned rows.
        let cc = |n: &str, d: &str| CargoCommand { name: n.into(), desc: d.into() };
        let cmds = vec![cc("build, b", "Compile the current package"), cc("run, r", "Run a binary")];
        let lines = cargo_cheatsheet_lines(&cmds);
        assert_eq!(lines[0], "COMMANDS");
        assert_eq!(lines[1], "  build, b  Compile the current package"); // padded to widest name
        assert_eq!(lines[2], "  run, r    Run a binary");
        assert_eq!(cargo_cheatsheet_lines(&[]), vec!["COMMANDS".to_string()]);
    }

    #[test]
    fn npm_cheatsheet_lays_names_in_columns() {
        assert_eq!(subcommand_path("npm install --save", "npm"), vec!["install"]);
        // Names-only, packed into padded columns under a COMMANDS header.
        let names: Vec<String> = ["access", "audit", "ci", "run"].iter().map(|s| s.to_string()).collect();
        let lines = npm_cheatsheet_lines(&names);
        assert_eq!(lines[0], "COMMANDS");
        // Every name appears, and no row exceeds the nominal width budget.
        let joined = lines[1..].join(" ");
        for n in &names {
            assert!(joined.contains(n.as_str()), "missing {n}");
        }
        assert!(lines.iter().all(|l| l.chars().count() <= 78));
        assert_eq!(npm_cheatsheet_lines(&[]), vec!["COMMANDS".to_string()]);
    }

    #[test]
    fn docker_cheatsheet_groups_and_aligns() {
        assert_eq!(subcommand_path("docker container ls", "docker"), vec!["container", "ls"]);
        let dc = |n: &str, d: &str, s: &str| DockerCommand {
            name: n.into(),
            desc: d.into(),
            section: s.into(),
        };
        let cmds = vec![
            dc("run", "Create and run a new container", "Common Commands"),
            dc("ps", "List containers", "Common Commands"),
            dc("container", "Manage containers", "Management Commands"),
        ];
        let lines = docker_cheatsheet_lines(&cmds);
        // Section header (upper-cased), then rows padded to the widest name ("container" = 9).
        assert_eq!(lines[0], "COMMON COMMANDS");
        assert_eq!(lines[1], "  run        Create and run a new container");
        assert_eq!(lines[2], "  ps         List containers");
        // A blank line separates sections, then the next header renders.
        assert!(lines.iter().any(|l| l.is_empty()));
        assert!(lines.iter().any(|l| l == "MANAGEMENT COMMANDS"));
        assert!(docker_cheatsheet_lines(&[]).is_empty());
    }

    #[test]
    fn kubectl_cheatsheet_groups_and_aligns() {
        assert_eq!(subcommand_path("kubectl config use-context", "kubectl"), vec!["config", "use-context"]);
        let kc = |n: &str, d: &str, s: &str| KubectlCommand {
            name: n.into(),
            desc: d.into(),
            section: s.into(),
        };
        let cmds = vec![
            kc("create", "Create a resource", "Basic Commands (Beginner)"),
            kc("get", "Display one or many resources", "Basic Commands (Beginner)"),
            kc("rollout", "Manage the rollout of a resource", "Deploy Commands"),
        ];
        let lines = kubectl_cheatsheet_lines(&cmds);
        // Qualified section header (upper-cased), then rows padded to the widest name ("rollout" = 7).
        assert_eq!(lines[0], "BASIC COMMANDS (BEGINNER)");
        assert_eq!(lines[1], "  create   Create a resource");
        assert!(lines.iter().any(|l| l.is_empty()));
        assert!(lines.iter().any(|l| l == "DEPLOY COMMANDS"));
        assert!(kubectl_cheatsheet_lines(&[]).is_empty());
    }

    #[test]
    fn helm_cheatsheet_groups_and_aligns() {
        assert_eq!(subcommand_path("helm repo add", "helm"), vec!["repo", "add"]);
        let hc = |n: &str, d: &str| HelmCommand {
            name: n.into(),
            desc: d.into(),
            section: "Available Commands".into(),
        };
        let cmds = vec![
            hc("create", "create a new chart with the given name"),
            hc("install", "install a chart"),
            hc("repo", "add, list, remove, update chart repositories"),
        ];
        let lines = helm_cheatsheet_lines(&cmds);
        // Cobra section header (upper-cased), then rows padded to the widest name ("install" = 7).
        assert_eq!(lines[0], "AVAILABLE COMMANDS");
        assert_eq!(lines[1], "  create   create a new chart with the given name");
        assert_eq!(lines[2], "  install  install a chart");
        assert!(helm_cheatsheet_lines(&[]).is_empty());
    }

    #[test]
    fn aws_cheatsheet_lays_names_in_columns() {
        assert_eq!(subcommand_path("aws s3 ls", "aws"), vec!["s3", "ls"]);
        // Names-only, packed into padded columns under a COMMANDS header (like npm).
        let names: Vec<String> = ["acm", "dynamodb", "ec2", "s3"].iter().map(|s| s.to_string()).collect();
        let lines = aws_cheatsheet_lines(&names);
        assert_eq!(lines[0], "COMMANDS");
        let joined = lines[1..].join(" ");
        for n in &names {
            assert!(joined.contains(n.as_str()), "missing {n}");
        }
        assert!(lines.iter().all(|l| l.chars().count() <= 78));
        assert_eq!(aws_cheatsheet_lines(&[]), vec!["COMMANDS".to_string()]);
    }

    #[test]
    fn url_preview_detect_and_format() {
        assert_eq!(detect_url("https://example.com/a").as_deref(), Some("https://example.com/a"));
        assert_eq!(detect_url("curl -s 'http://x.test/p'").as_deref(), Some("http://x.test/p"));
        assert_eq!(detect_url("ls -la"), None);
        assert_eq!(detect_url("ftp://nope.test"), None);
        let p = Preview {
            url: "https://example.com/final".into(),
            kind: PreviewKind::Html,
            content_type: Some("text/html".into()),
            title: Some("Title".into()),
            description: Some("A page.".into()),
            site_name: Some("Example".into()),
            image_url: Some("https://cdn.example.com/i.png".into()),
            text_snippet: None,
        };
        let text = format_preview(&p);
        assert!(text.starts_with("Title\nExample\n"));
        assert!(text.contains("A page."));
        assert!(text.contains("🖼 https://cdn.example.com/i.png"));
    }

    #[test]
    fn git_status_parses_and_groups() {
        // Consumes the pinned sampa-gitdec: porcelain v1 → branch + grouped changes.
        let porcelain = "## main...origin/main [ahead 1]\nM  staged.rs\n M unstaged.rs\n?? new.txt\n";
        let st = parse_status(porcelain).expect("porcelain v1 parses");
        assert_eq!(st.branch, "main");
        assert_eq!(st.upstream.as_deref(), Some("origin/main"));
        assert_eq!(st.ahead, 1);
        assert_eq!(st.staged.len(), 1);
        assert_eq!(st.unstaged.len(), 1);
        assert_eq!(st.untracked.len(), 1);
        assert!(!st.is_clean());
        // A branch line with no changes is a clean, non-None status.
        let clean = parse_status("## main\n").expect("clean repo is a real answer");
        assert!(clean.is_clean());
        // Non-porcelain text fails safe to None.
        assert!(parse_status("On branch main\nnothing to commit\n").is_none());
    }

    #[test]
    fn palette_scroll_window() {
        // Fits entirely → always start at 0.
        assert_eq!(palette_window(7, 8, 10), 0);
        // Larger than the window → center the selection, clamped to both ends.
        assert_eq!(palette_window(0, 100, 10), 0);
        assert_eq!(palette_window(50, 100, 10), 45);
        assert_eq!(palette_window(99, 100, 10), 90); // clamped so the last row shows
    }

    #[test]
    fn search_navigation_wraps() {
        assert_eq!(search_step_index(0, 3, true), 1);
        assert_eq!(search_step_index(2, 3, true), 0); // wrap forward
        assert_eq!(search_step_index(0, 3, false), 2); // wrap backward
        assert_eq!(search_step_index(1, 3, false), 0);
    }

    #[test]
    fn search_nearest_match_pick() {
        let starts = [-30, -10, -2, 5];
        assert_eq!(nearest_match_index(&starts, -12), 1); // first at/below view top
        assert_eq!(nearest_match_index(&starts, -2), 2);
        assert_eq!(nearest_match_index(&starts, 100), 3); // none below → last
        assert_eq!(nearest_match_index(&starts, -100), 0);
    }

    #[test]
    fn search_bar_formatting() {
        assert_eq!(format_search_bar("", 0, 0), "  /\u{2582}"); // empty query: no counter
        assert_eq!(format_search_bar("err", 0, 0), "  /err\u{2582}   no matches");
        assert_eq!(format_search_bar("err", 5, 1), "  /err\u{2582}   2/5"); // 1-based counter
    }

    #[test]
    fn tab_bar_geometry() {
        // Bar hidden with ≤1 tab (top is the normal padding), shown with >1.
        assert_eq!(top_offset(1), PAD);
        assert_eq!(top_offset(3), TAB_BAR_H);
        // Equal-width segments; clicks map to the segment under the pixel, clamped.
        assert_eq!(tab_at_px(10.0, 300.0, 3), 0); // segment 0 = [0,100)
        assert_eq!(tab_at_px(150.0, 300.0, 3), 1); // segment 1 = [100,200)
        assert_eq!(tab_at_px(299.0, 300.0, 3), 2); // segment 2 = [200,300)
        assert_eq!(tab_at_px(1000.0, 300.0, 3), 2); // past the end → last tab

        // The "+" button occupies the rightmost NEW_TAB_W; tabs share the rest.
        let w = 300.0;
        let area = tabs_area_w(w); // 300 - NEW_TAB_W
        assert_eq!(tab_bar_hit((area + 1.0) as f64, w, 3), None); // in the "+" zone
        assert_eq!(tab_bar_hit((w - 1.0) as f64, w, 3), None); // far right → "+"
        assert_eq!(tab_bar_hit(1.0, w, 3), Some(0)); // first tab
        assert_eq!(tab_bar_hit((area - 1.0) as f64, w, 3), Some(2)); // last tab, still left of "+"
    }

    #[test]
    fn move_index_remaps_after_reorder() {
        // Move tab 0 → 2 in [A,B,C,D] → [B,C,A,D]: the moved index becomes `to`, the ones it
        // passed shift left, the rest stay.
        assert_eq!(move_index(0, 0, 2), 2); // the moved element
        assert_eq!(move_index(1, 0, 2), 0); // B shifted left
        assert_eq!(move_index(2, 0, 2), 1); // C shifted left
        assert_eq!(move_index(3, 0, 2), 3); // D untouched (past the range)
        // Move tab 3 → 1 in [A,B,C,D] → [A,D,B,C]: the ones it passed shift right.
        assert_eq!(move_index(3, 3, 1), 1);
        assert_eq!(move_index(1, 3, 1), 2);
        assert_eq!(move_index(2, 3, 1), 3);
        assert_eq!(move_index(0, 3, 1), 0); // before the range, untouched
        // No-op move leaves everything put.
        assert_eq!(move_index(2, 1, 1), 2);
    }

    #[test]
    fn tab_label_formats() {
        assert_eq!(tab_label("zsh", 0), "1: zsh");
        assert_eq!(tab_label("", 1), "2: shell"); // blank → "shell"
        assert_eq!(tab_label("a-very-long-tab-title-here", 0), "1: a-very-long-tab-ti…");
    }

    #[test]
    fn tab_active_index_after_close() {
        // 4 tabs [0,1,2,3], active=2 → 3 remain after a close.
        assert_eq!(active_after_close(2, 0, 3), 1); // closed before active → shift down
        assert_eq!(active_after_close(2, 2, 3), 2); // closed active (not last) → next shifts in
        assert_eq!(active_after_close(2, 3, 3), 2); // closed after active → unchanged
        assert_eq!(active_after_close(3, 3, 3), 2); // closed active==last → clamp to new last
    }

    #[test]
    fn cursor_style_and_blink_in_snapshot() {
        let (mut term, _r, _a) = proxy_term(10, 2);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"X");
        // Block draws by inverting the cell (not recorded); bar/underline are recorded.
        let block = build_snapshot(&term, &Theme::default(), CursorStyle::Block, true);
        assert!(block.cursor.is_none());
        let bar = build_snapshot(&term, &Theme::default(), CursorStyle::Bar, true);
        assert!(bar.cursor.is_some());
        // blink off (cursor_on=false) hides the cursor entirely.
        let off = build_snapshot(&term, &Theme::default(), CursorStyle::Underline, false);
        assert!(off.cursor.is_none());
    }

    #[test]
    fn tab_skipped_cell_renders_blank_not_control() {
        // `du`-style output: a value, a TAB, then a name. The columns the tab advanced
        // over must display as spaces — never a raw control char, which the glyph shaper
        // would draw as a tofu box (regression: `3.1M<box>bin`).
        let (mut term, _r, _a) = proxy_term(20, 2);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"3.1M\tbin");
        let colors = term.renderable_content().colors;
        for col in 4..8 {
            let cell = cell_vis(&term.grid()[Line(0)][Column(col)], colors, false, false, SELECTION_BG);
            assert!(!cell.c.is_control(), "tab-region col {col} must not be a control char, got {:?}", cell.c);
        }
    }

    #[test]
    fn osc8_hyperlink_tracked() {
        let (mut term, _r, _a) = proxy_term(20, 2);
        let mut parser: Processor = Processor::new();
        // OSC 8 ; ; https://example.com  <X>  OSC 8 ; ;  (close)
        parser.advance(&mut term, b"\x1b]8;;https://example.com\x1b\\X\x1b]8;;\x1b\\");
        let colors = term.renderable_content().colors;
        let cell = cell_vis(&term.grid()[Line(0)][Column(0)], colors, false, false, SELECTION_BG);
        assert!(cell.hyperlink, "cell should carry an OSC-8 hyperlink");
    }

    #[test]
    fn file_links_are_found_but_not_drawn_as_links() {
        let (mut term, _r, _a) = proxy_term(20, 3);
        let mut parser: Processor = Processor::new();
        let link = |name: &str| format!("\x1b]8;;file://box/{name}\x1b\\{name}\x1b]8;;\x1b\\");
        // Two columns (the second with an -F slash), a web link, and a name that fills the row.
        let full = "z".repeat(20);
        let out = format!(
            "{}  {}/\r\n\x1b]8;;https://e.com\x1b\\web\x1b]8;;\x1b\\\r\n{}",
            link("aa"), link("bbb"), link(&full)
        );
        parser.advance(&mut term, out.as_bytes());
        assert_eq!(
            file_links(&term),
            vec![(0, 2, "file://box/aa".to_string()), (0, 8, "file://box/bbb".to_string())]
        );
        let snap = build_snapshot(&term, &Theme::default(), CursorStyle::Block, false);
        assert!(!snap.cell(0, 0).hyperlink, "a file link must not be underlined");
        assert!(snap.cell(1, 0).hyperlink, "a web link still is");
    }

    #[test]
    fn badge_shapes_differ_without_colour() {
        let shape = |b| badge_shape(b, 8.0, &Theme::default()).0;
        let (git, both, claude) = (shape(Badge::Git), shape(Badge::GitClaude), shape(Badge::Claude));
        assert!(git[1] < both[1], "git + Claude is the larger dot");
        assert!(git[0] < 0.0 && both[0] < 0.0, "dots are filled");
        assert!(claude[0] > 0.0 && claude[0] < claude[1], "Claude alone is a ring");
        assert!(both[1] <= 4.0, "a badge stays inside its cell");
    }

    #[test]
    fn iterm_image_decodes_and_caps() {
        use base64::Engine;
        use std::io::Cursor;
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(2, 2, image::Rgba([9, 9, 9, 255])))
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let payload = format!("1337;File=inline=1:{b64}").into_bytes();
        let dec = parse_iterm_image(&payload).expect("decode");
        assert_eq!((dec.width, dec.height), (2, 2));
        assert_eq!(dec.rgba.len(), 2 * 2 * 4);
        // Wrong prefix / bad base64 → None.
        assert!(parse_iterm_image(b"9999;File=x:AAAA").is_none());
        assert!(parse_iterm_image(b"1337;File=inline=1:not base64!!").is_none());
    }

    #[test]
    fn image_scanner_extracts_osc1337() {
        let mut sc = ImageScanner::new();
        let p = sc.feed(b"\x1b]1337;File=inline=1:AAAA\x07"); // BEL-terminated
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].0, "\x1b]1337;File=inline=1:AAAA\x07".len()); // offset past BEL
        assert!(p[0].1.starts_with(b"1337;File="));
        // A non-1337 OSC (title) is ignored.
        assert!(ImageScanner::new().feed(b"\x1b]0;title\x07").is_empty());
        // Split across chunks, ST-terminated.
        let mut sc2 = ImageScanner::new();
        assert!(sc2.feed(b"\x1b]1337;File=x:AA").is_empty());
        assert_eq!(sc2.feed(b"AA\x1b\\").len(), 1);
    }

    #[test]
    fn config_hex_and_family_helpers() {
        assert_eq!(parse_hex("#ff8800"), Some([0xff, 0x88, 0x00]));
        assert_eq!(parse_hex("  #000102 "), Some([0, 1, 2]));
        assert!(parse_hex("ff8800").is_none()); // missing '#'
        assert!(parse_hex("#abc").is_none()); // wrong length
        assert_eq!(primary_family("MesloLGS NF, Hack, monospace"), "MesloLGS NF");
        assert_eq!(primary_family("\"JetBrains Mono\", monospace"), "JetBrains Mono");
    }

    #[test]
    fn config_colors_load_into_the_vt_table() {
        let mut cfg = sampa_config::Config::from_toml("").unwrap();
        cfg.colors.black = "#123456".into();
        cfg.colors.foreground = "#abcdef".into();
        let (mut term, _r, _a) = proxy_term(4, 2);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, &color_setup(&cfg.colors));
        let colors = term.renderable_content().colors;
        // resolve() now returns the config values (it consults the table first).
        assert_eq!(
            resolve(AnsiColor::Named(NamedColor::Black), colors, DEFAULT_FG, false),
            [0x12, 0x34, 0x56]
        );
        assert_eq!(
            resolve(AnsiColor::Named(NamedColor::Foreground), colors, DEFAULT_FG, false),
            [0xab, 0xcd, 0xef]
        );
    }

    #[test]
    fn safe_url_scheme_gate() {
        assert!(is_safe_url("https://example.com"));
        assert!(is_safe_url("http://x"));
        assert!(!is_safe_url("file:///etc/passwd"));
        assert!(!is_safe_url("javascript:alert(1)"));
        assert!(!is_safe_url("mailto:a@b.c"));
    }

    #[test]
    fn plain_url_detection() {
        let row = "see https://rust-lang.org/tools for more";
        let i = row.find("https").unwrap();
        assert_eq!(url_at(row, i + 3).as_deref(), Some("https://rust-lang.org/tools"));
        // Leading/trailing punctuation is stripped.
        assert_eq!(url_at("(https://x.io).", 5).as_deref(), Some("https://x.io"));
        // Non-URL token / whitespace → None.
        assert!(url_at("hello world", 2).is_none());
        assert!(url_at("a https://x.io", 1).is_none());
    }

    #[test]
    fn url_span_covers_the_link_for_highlighting() {
        // The span is the URL's own char columns (not the surrounding token) so the accent
        // underline lands exactly on the link.
        let row = "see https://rust-lang.org x";
        let (url, s, e) = url_span_at(row, 6).unwrap();
        assert_eq!(url, "https://rust-lang.org");
        assert_eq!(&row[..s], "see ");
        assert_eq!(s, 4);
        assert_eq!(e, 4 + "https://rust-lang.org".len() - 1);
        // Trailing punctuation is excluded from the span, and a leading `(` shifts the start.
        let (url2, s2, e2) = url_span_at("(https://x.io).", 5).unwrap();
        assert_eq!(url2, "https://x.io");
        assert_eq!(s2, 1); // after the '('
        assert_eq!(e2, 1 + "https://x.io".len() - 1); // before the ')'
    }

    #[test]
    fn sgr_underline_and_strike_flags() {
        let (term,) = drive(b"\x1b[4mU\x1b[0m\x1b[9mS", 10);
        let colors = term.renderable_content().colors;
        let u = cell_vis(&term.grid()[Line(0)][Column(0)], colors, false, false, SELECTION_BG);
        let s = cell_vis(&term.grid()[Line(0)][Column(1)], colors, false, false, SELECTION_BG);
        assert!(u.underline == UnderlineKind::Single && !u.strike, "cell 0 single-underlined only");
        assert!(s.strike && s.underline == UnderlineKind::None, "cell 1 struck only");
    }

    #[test]
    fn sgr_styled_underlines() {
        // 4:2 double, 4:3 curly, 4:4 dotted, 4:5 dashed, then 58 sets the underline colour.
        let (term,) = drive(b"\x1b[4:2mD\x1b[4:3mC\x1b[4:4mO\x1b[4:5mA\x1b[58:2::255:0:0mR", 10);
        let colors = term.renderable_content().colors;
        let k = |col| cell_vis(&term.grid()[Line(0)][Column(col)], colors, false, false, SELECTION_BG);
        assert_eq!(k(0).underline, UnderlineKind::Double, "4:2 -> double");
        assert_eq!(k(1).underline, UnderlineKind::Curly, "4:3 -> curly");
        assert_eq!(k(2).underline, UnderlineKind::Dotted, "4:4 -> dotted");
        assert_eq!(k(3).underline, UnderlineKind::Dashed, "4:5 -> dashed");
        assert_eq!(k(4).underline_color, Some([255, 0, 0]), "SGR 58 sets underline colour");
    }

    // --- keyboard encoding (§8.1) ---
    fn named(n: NamedKey, shift: bool, alt: bool, ctrl: bool, app: bool) -> Vec<u8> {
        encode_key(&Key::Named(n), None, shift, alt, ctrl, app, false, false, 1)
    }
    fn chr(s: &str, shift: bool, alt: bool, ctrl: bool) -> Vec<u8> {
        encode_key(&Key::Character(s.into()), None, shift, alt, ctrl, false, false, false, 1)
    }

    #[test]
    fn focus_report_bytes() {
        // XTFOCUS (DECSET 1004): CSI I on focus-in, CSI O on focus-out.
        assert_eq!(focus_report(true), b"\x1b[I");
        assert_eq!(focus_report(false), b"\x1b[O");
    }

    #[test]
    fn kitty_keyboard_disambiguate_encoding() {
        // (shift, alt, ctrl, super) → the kitty CSI u bytes.
        let kc = |s: &str, sh, al, ct, su| encode_key_kitty(&Key::Character(s.into()), Some(s), sh, al, ct, su, false, false, false, 1, false, false);
        let kn = |n, sh, al, ct, su| encode_key_kitty(&Key::Named(n), None, sh, al, ct, su, false, false, false, 1, false, false);

        // Esc is always disambiguated (bare ESC is ambiguous), unmodified → `CSI 27 u`.
        assert_eq!(kn(NamedKey::Escape, false, false, false, false), b"\x1b[27u");
        // Ctrl+I is now distinct from Tab, Ctrl+M from Enter: base codepoint + mods (ctrl = 5).
        assert_eq!(kc("i", false, false, true, false), b"\x1b[105;5u");
        assert_eq!(kc("m", false, false, true, false), b"\x1b[109;5u");
        // Shift is in the modifier field, not the codepoint (Ctrl+Shift+A = 'a' + mods 6).
        assert_eq!(kc("A", true, false, true, false), b"\x1b[97;6u");
        // Alt+key is CSI u, not an ESC-prefixed byte (alt = 3); Super sets bit 8 (→ 9).
        assert_eq!(kc("x", false, true, false, false), b"\x1b[120;3u");
        assert_eq!(kc("x", false, false, false, true), b"\x1b[120;9u");
        // Modified Enter/Tab/Backspace/Space use their CSI u codepoints.
        assert_eq!(kn(NamedKey::Enter, false, false, true, false), b"\x1b[13;5u");
        assert_eq!(kn(NamedKey::Tab, true, false, false, false), b"\x1b[9;2u"); // Shift+Tab
        assert_eq!(kn(NamedKey::Backspace, false, true, false, false), b"\x1b[127;3u");
        assert_eq!(kn(NamedKey::Space, false, false, true, false), b"\x1b[32;5u");

        // Plain typing is untouched (defers to the legacy encoder): 'a' → "a", Shift 'A' → "A".
        assert_eq!(kc("a", false, false, false, false), b"a");
        assert_eq!(kc("A", true, false, false, false), b"A");
        // Unmodified Enter/Tab/Backspace stay legacy (\r, \t, DEL) — only the ambiguous cases change.
        assert_eq!(kn(NamedKey::Enter, false, false, false, false), b"\r");
        assert_eq!(kn(NamedKey::Tab, false, false, false, false), b"\t");
        // Functional keys defer to the legacy CSI forms (which already carry the modifier).
        assert_eq!(kn(NamedKey::ArrowUp, false, false, false, false), b"\x1b[A");
        assert_eq!(kn(NamedKey::ArrowUp, false, false, true, false), b"\x1b[1;5A");
    }

    #[test]
    fn kitty_keyboard_event_types_releases() {
        // event = 3 is a key release (the "report event types" level). There is no text on a
        // release, so *every* key is an escape carrying the `:3` sub-parameter.
        let rc = |s: &str, sh, al, ct| encode_key_kitty(&Key::Character(s.into()), Some(s), sh, al, ct, false, false, false, false, 3, false, false);
        let rn = |n, sh, al, ct| encode_key_kitty(&Key::Named(n), None, sh, al, ct, false, false, false, false, 3, false, false);

        // A plain text key that PRESSED sends "a" now reports its release as CSI u (mods 1 :3).
        assert_eq!(rc("a", false, false, false), b"\x1b[97;1:3u");
        assert_eq!(rc("A", true, false, false), b"\x1b[97;2:3u"); // Shift release (mods 2)
        assert_eq!(rc("c", false, false, true), b"\x1b[99;5:3u"); // Ctrl+C release
        // The special keys carry the event too, even unmodified.
        assert_eq!(rn(NamedKey::Escape, false, false, false), b"\x1b[27;1:3u");
        assert_eq!(rn(NamedKey::Enter, false, false, false), b"\x1b[13;1:3u");
        assert_eq!(rn(NamedKey::Space, false, false, false), b"\x1b[32;1:3u");
        // Functional keys report the release in their legacy form with the event sub-parameter.
        assert_eq!(rn(NamedKey::ArrowUp, false, false, false), b"\x1b[1;1:3A");
        assert_eq!(rn(NamedKey::ArrowUp, false, false, true), b"\x1b[1;5:3A");
        assert_eq!(rn(NamedKey::Delete, false, false, false), b"\x1b[3;1:3~");
        assert_eq!(rn(NamedKey::F5, false, false, false), b"\x1b[15;1:3~");
    }

    #[test]
    fn kitty_keyboard_report_all_keys() {
        // report-all-keys-as-esc (CSI > 8 u): a plain press that would send text is an escape
        // instead. `ac`/`an` are presses with report_all on.
        let ac = |s: &str| encode_key_kitty(&Key::Character(s.into()), Some(s), false, false, false, false, false, false, false, 1, true, false);
        let an = |n| encode_key_kitty(&Key::Named(n), None, false, false, false, false, false, false, false, 1, true, false);

        // Plain letters/digits become `CSI <code> u` instead of their text.
        assert_eq!(ac("a"), b"\x1b[97u");
        assert_eq!(ac("1"), b"\x1b[49u");
        // Shift is still in the modifier field (not the codepoint): `A` → 'a' + mods 2.
        let shift_a = encode_key_kitty(&Key::Character("A".into()), Some("A"), true, false, false, false, false, false, false, 1, true, false);
        assert_eq!(shift_a, b"\x1b[97;2u");
        // Enter/Tab/Backspace/Space now escape on a plain press too.
        assert_eq!(an(NamedKey::Enter), b"\x1b[13u");
        assert_eq!(an(NamedKey::Space), b"\x1b[32u");
        // Functional keys are already escapes — unchanged by report-all.
        assert_eq!(an(NamedKey::ArrowUp), b"\x1b[A");
        // Without report-all, a plain press is still text (unchanged disambiguate behaviour).
        assert_eq!(
            encode_key_kitty(&Key::Character("a".into()), Some("a"), false, false, false, false, false, false, false, 1, false, false),
            b"a"
        );
    }

    #[test]
    fn kitty_keyboard_associated_text() {
        // report-associated-text (CSI > 16 u), used with report-all: a key that produces
        // insertable text carries that text as a third field `CSI <code>;<mods>;<text> u`, so an
        // app receiving every key as an escape still learns what was typed. `at` is a press with
        // both report-all and associated-text on.
        let at = |s: &str, sh: bool, al: bool, ct: bool| {
            encode_key_kitty(&Key::Character(s.into()), Some(s), sh, al, ct, false, false, false, false, 1, true, true)
        };

        // Plain letters/digits: base code, empty (default) modifier field, then the text codepoint.
        assert_eq!(at("a", false, false, false), b"\x1b[97;;97u");
        assert_eq!(at("1", false, false, false), b"\x1b[49;;49u");
        // Shift is a real modifier (field 2) and the text is the *shifted* result: 'a'+shift → "A".
        assert_eq!(at("A", true, false, false), b"\x1b[97;2;65u");
        // A symbol reached via Shift keeps the base-layout code but reports the produced glyph.
        assert_eq!(at("!", true, false, false), b"\x1b[33;2;33u");
        // Ctrl/Alt/Super produce a control action, not text — no text field is attached.
        assert_eq!(at("c", false, false, true), b"\x1b[99;5u"); // Ctrl+C
        assert_eq!(at("a", false, true, false), b"\x1b[97;3u"); // Alt+a
        // Space carries its text when winit reports it; functional keys (text None) do not.
        assert_eq!(
            encode_key_kitty(&Key::Named(NamedKey::Space), Some(" "), false, false, false, false, false, false, false, 1, true, true),
            b"\x1b[32;;32u"
        );
        assert_eq!(
            encode_key_kitty(&Key::Named(NamedKey::Enter), None, false, false, false, false, false, false, false, 1, true, true),
            b"\x1b[13u"
        );
        // A release never carries text even with the flag on.
        assert_eq!(
            encode_key_kitty(&Key::Character("a".into()), Some("a"), false, false, false, false, false, false, false, 3, false, true),
            b"\x1b[97;1:3u"
        );
        // Associated text alone (no report-all): a plain press is still text — nothing to attach to.
        assert_eq!(
            encode_key_kitty(&Key::Character("a".into()), Some("a"), false, false, false, false, false, false, false, 1, false, true),
            b"a"
        );
    }

    #[test]
    fn kitty_keyboard_key_repeat() {
        // Auto-repeat is event type 2, encoded exactly like a press but with `:2`. All forms below
        // were captured from the reference terminal (kitty 0.49.1) under the matching flag sets.
        // `event = 2` is only ever passed when the app enabled event types (gated in dispatch).
        let rep = |s: &str, sh, al, ct, report_all, assoc| {
            encode_key_kitty(&Key::Character(s.into()), Some(s), sh, al, ct, false, false, false, false, 2, report_all, assoc)
        };

        // Without report-all a plain key repeats as its text — same as the press (flag 3).
        assert_eq!(rep("a", false, false, false, false, false), b"a");
        assert_eq!(rep("a", false, false, false, false, true), b"a"); // assoc alone doesn't escape it
        // With report-all the repeat is the escape form plus `:2`; the modifier value is explicit
        // (`1:2`) because the event sub-parameter needs a value before it (flag 11).
        assert_eq!(rep("a", false, false, false, true, false), b"\x1b[97;1:2u");
        // With associated text too, the produced text is the third field (flag 27).
        assert_eq!(rep("a", false, false, false, true, true), b"\x1b[97;1:2;97u");
        // Shift is a real modifier; base code stays 'a', text is the shifted "A".
        assert_eq!(rep("A", true, false, false, true, true), b"\x1b[97;2:2;65u");
        // Ctrl/Alt produce a control action, not text — the repeat carries no text field.
        assert_eq!(rep("c", false, false, true, true, true), b"\x1b[99;5:2u"); // Ctrl+C repeat
        // A modified key repeats in escape form even without report-all (it is already an escape).
        assert_eq!(rep("c", false, false, true, false, false), b"\x1b[99;5:2u");
        // Functional keys repeat via their legacy form carrying `:2`.
        assert_eq!(
            encode_key_kitty(&Key::Named(NamedKey::ArrowUp), None, false, false, false, false, false, false, false, 2, false, false),
            b"\x1b[1;1:2A"
        );
    }

    #[test]
    fn kitty_keyboard_mode_stack() {
        let mut s: Vec<u8> = Vec::new();
        // Push sets the current flags; Query reports them as `CSI ? flags u`.
        assert_eq!(apply_kitty_keyboard(&mut s, KittyKbd::Push(1)), None);
        assert_eq!(s.last(), Some(&1));
        assert_eq!(apply_kitty_keyboard(&mut s, KittyKbd::Query), Some(b"\x1b[?1u".to_vec()));
        // Set: mode 2 ORs bits, mode 3 clears, mode 1 replaces.
        apply_kitty_keyboard(&mut s, KittyKbd::Set(0b110, 2));
        assert_eq!(s.last(), Some(&0b111));
        apply_kitty_keyboard(&mut s, KittyKbd::Set(0b100, 3));
        assert_eq!(s.last(), Some(&0b011));
        apply_kitty_keyboard(&mut s, KittyKbd::Set(0b1, 1));
        assert_eq!(s.last(), Some(&0b1));
        // Push nests; Pop unwinds; empty stack → flags 0 (protocol off).
        apply_kitty_keyboard(&mut s, KittyKbd::Push(0b10));
        assert_eq!(s.last(), Some(&0b10));
        apply_kitty_keyboard(&mut s, KittyKbd::Pop(1));
        assert_eq!(s.last(), Some(&0b1)); // back to the pushed disambiguate flag
        apply_kitty_keyboard(&mut s, KittyKbd::Pop(9)); // over-pop is clamped
        assert_eq!(apply_kitty_keyboard(&mut s, KittyKbd::Query), Some(b"\x1b[?0u".to_vec()));
    }

    #[test]
    fn kitty_mode_sequences_scan_and_apply() {
        // The scanner recognises the four `… u` forms alacritty ignores; feeding them and
        // applying the events drives the shadow stack — end to end, mode off → on → off.
        let mut sc = DecrqcraScanner::new();
        let mut stack: Vec<u8> = Vec::new();
        let run = |sc: &mut DecrqcraScanner, stack: &mut Vec<u8>, bytes: &[u8]| {
            for (_, ev) in sc.feed(bytes) {
                if let ScanEvent::KittyKeyboard(op) = ev {
                    apply_kitty_keyboard(stack, op);
                }
            }
        };
        run(&mut sc, &mut stack, b"\x1b[>1u"); // push disambiguate
        assert_eq!(stack.last().copied().unwrap_or(0) & 1, 1, "CSI >1u enables disambiguate");
        run(&mut sc, &mut stack, b"\x1b[<1u"); // pop
        assert_eq!(stack.last().copied().unwrap_or(0) & 1, 0, "CSI <1u disables it");
        // A bare `>u`/malformed prefix that isn't a kitty form doesn't corrupt the stack.
        run(&mut sc, &mut stack, b"\x1b[=5;1u"); // set flags = 5
        assert_eq!(stack.last(), Some(&5));
    }

    #[test]
    fn decscusr_drives_cursor_shape() {
        // The seeded config default is honoured until an app sends DECSCUSR (`CSI Ps SP q`).
        let seeded = |style, blink| {
            Term::new(
                TermConfig { default_cursor_style: seed_cursor_style(style, blink), ..TermConfig::default() },
                &TermSize::new(10, 3),
                VoidListener,
            )
        };
        assert_eq!(cursor_style_of(&seeded(CursorStyle::Bar, true)), CursorStyle::Bar); // config seed
        // Then DECSCUSR overrides it live: 6=steady bar, 4=underline, 2=block.
        let mut parser: Processor = Processor::new();
        let mut term = seeded(CursorStyle::Block, false);
        assert_eq!(cursor_style_of(&term), CursorStyle::Block);
        parser.advance(&mut term, b"\x1b[6 q");
        assert_eq!(cursor_style_of(&term), CursorStyle::Bar);
        parser.advance(&mut term, b"\x1b[4 q");
        assert_eq!(cursor_style_of(&term), CursorStyle::Underline);
        parser.advance(&mut term, b"\x1b[2 q");
        assert_eq!(cursor_style_of(&term), CursorStyle::Block);
    }

    #[test]
    fn app_keypad_encodes_numpad_ss3() {
        // In DECKPAM mode a numpad key sends its SS3 code (digits, operators, keypad Enter).
        let kp = |k: Key| encode_key(&k, None, false, false, false, false, true, true, 1);
        assert_eq!(kp(Key::Character("0".into())), b"\x1bOp");
        assert_eq!(kp(Key::Character("1".into())), b"\x1bOq");
        assert_eq!(kp(Key::Character("9".into())), b"\x1bOy");
        assert_eq!(kp(Key::Character("+".into())), b"\x1bOk");
        assert_eq!(kp(Key::Character("-".into())), b"\x1bOm");
        assert_eq!(kp(Key::Character(".".into())), b"\x1bOn");
        assert_eq!(kp(Key::Named(NamedKey::Enter)), b"\x1bOM");
        // Not in keypad mode → a numpad digit is just the digit (falls through to the char path).
        assert_eq!(
            encode_key(&Key::Character("1".into()), Some("1"), false, false, false, false, false, true, 1),
            b"1",
        );
        // Keypad mode on but the key is NOT from the numpad → unaffected (main-row `1`).
        assert_eq!(
            encode_key(&Key::Character("1".into()), Some("1"), false, false, false, false, true, false, 1),
            b"1",
        );
    }

    #[test]
    fn arrows_respect_decckm_and_modifiers() {
        assert_eq!(named(NamedKey::ArrowUp, false, false, false, false), b"\x1b[A".to_vec());
        assert_eq!(named(NamedKey::ArrowUp, false, false, false, true), b"\x1bOA".to_vec());
        assert_eq!(named(NamedKey::ArrowUp, true, false, false, false), b"\x1b[1;2A".to_vec());
        // A modifier forces the CSI form even in application-cursor mode.
        assert_eq!(named(NamedKey::ArrowUp, false, false, true, true), b"\x1b[1;5A".to_vec());
    }

    #[test]
    fn function_and_editing_keys() {
        assert_eq!(named(NamedKey::F1, false, false, false, false), b"\x1bOP".to_vec());
        assert_eq!(named(NamedKey::F5, false, false, false, false), b"\x1b[15~".to_vec());
        assert_eq!(named(NamedKey::F5, true, false, false, false), b"\x1b[15;2~".to_vec());
        assert_eq!(named(NamedKey::Delete, false, false, false, false), b"\x1b[3~".to_vec());
        assert_eq!(named(NamedKey::Delete, false, false, true, false), b"\x1b[3;5~".to_vec());
        assert_eq!(named(NamedKey::Home, false, false, false, true), b"\x1bOH".to_vec());
    }

    #[test]
    fn control_meta_and_backtab() {
        assert_eq!(chr("a", false, false, true), vec![1]); // Ctrl-A
        assert_eq!(named(NamedKey::Space, false, false, true, false), vec![0]); // Ctrl-Space
        assert_eq!(chr("a", false, true, false), b"\x1ba".to_vec()); // Alt-a (Meta)
        assert_eq!(chr("a", false, false, false), b"a".to_vec());
        assert_eq!(named(NamedKey::Tab, true, false, false, false), b"\x1b[Z".to_vec()); // back-tab
    }

    #[test]
    fn decckm_mode_is_tracked() {
        // `ESC [ ? 1 h` enables application-cursor mode; window_event reads exactly this.
        let (term,) = drive(b"\x1b[?1h", 10);
        assert!(term.mode().contains(TermMode::APP_CURSOR));
    }

    // --- mouse reporting (§8.2) ---
    #[test]
    fn mouse_sgr_encoding() {
        let mode = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(
            mouse_report(mode, 0, 0, 0, true, false, false, false, false).unwrap(),
            b"\x1b[<0;1;1M".to_vec()
        );
        assert_eq!(
            mouse_report(mode, 0, 0, 0, false, false, false, false, false).unwrap(),
            b"\x1b[<0;1;1m".to_vec()
        );
        // Ctrl+left press at col2/row3 → button 0+16, coords 3;4.
        assert_eq!(
            mouse_report(mode, 0, 2, 3, true, false, false, false, true).unwrap(),
            b"\x1b[<16;3;4M".to_vec()
        );
    }

    #[test]
    fn no_mouse_report_without_mode() {
        assert!(mouse_report(TermMode::NONE, 0, 0, 0, true, false, false, false, false).is_none());
    }

    #[test]
    fn mode_gates_selection_and_reporting() {
        // A DECCKM/mouse-mode escape from the app flips the flags the handlers read.
        let (term,) = drive(b"\x1b[?1000h\x1b[?1006h", 10);
        assert!(term.mode().contains(TermMode::MOUSE_REPORT_CLICK));
        assert!(term.mode().contains(TermMode::SGR_MOUSE));
    }

    // --- scrollback (§6.2) ---
    #[test]
    fn scrollback_display_offset_shifts_view() {
        let mut parser: Processor = Processor::new();
        let mut term = Term::new(TermConfig::default(), &TermSize::new(10, 3), VoidListener);
        for i in 0..8 {
            parser.advance(&mut term, format!("L{i}\r\n").as_bytes());
        }
        let bottom = build_snapshot(&term, &Theme::default(), CursorStyle::Block, true).to_text();
        assert!(bottom.contains("L7"), "bottom view: {bottom:?}");
        // Scroll up into history; the bottom line should no longer be the newest.
        term.scroll_display(Scroll::Delta(3));
        let scrolled = build_snapshot(&term, &Theme::default(), CursorStyle::Block, true).to_text();
        assert_ne!(bottom, scrolled, "view should change after scrolling up");
        assert!(scrolled.contains("L4"), "scrolled view: {scrolled:?}");
    }

    #[test]
    fn search_finds_matches_across_scrollback() {
        let mut parser: Processor = Processor::new();
        let mut term = Term::new(TermConfig::default(), &TermSize::new(20, 3), VoidListener);
        // "foo" appears on the first line (scrolled into history) and the last.
        parser.advance(&mut term, b"foo one\r\n");
        for i in 0..5 {
            parser.advance(&mut term, format!("line{i}\r\n").as_bytes());
        }
        parser.advance(&mut term, b"bar foo baz");

        let m = find_matches(&term, "foo", 100);
        assert_eq!(m.len(), 2, "should find both foo occurrences: {m:?}");
        // Matches come top-to-bottom: the scrollback one first (more negative line).
        assert!(m[0].start().line.0 < m[1].start().line.0);
        // The first "foo" starts at column 0 of its line.
        assert_eq!(m[0].start().column.0, 0);
        // Regex works too; a query with no match is empty; empty query is empty.
        assert_eq!(find_matches(&term, "line[0-9]", 100).len(), 5);
        assert!(find_matches(&term, "nope", 100).is_empty());
        assert!(find_matches(&term, "", 100).is_empty());
    }

    // --- selection (§8.3) ---
    #[test]
    fn selection_range_membership() {
        let range = SelectionRange::new(
            Point::new(Line(0), Column(2)),
            Point::new(Line(0), Column(5)),
            false,
        );
        assert!(in_selection(&range, 0, 2));
        assert!(in_selection(&range, 0, 4));
        assert!(in_selection(&range, 0, 5));
        assert!(!in_selection(&range, 0, 1));
        assert!(!in_selection(&range, 1, 3));
    }

    #[test]
    fn block_selection_is_rectangular() {
        // Alt-drag selects a block; a block range's membership is the rectangle [cols 2..=5]
        // on every row 0..=2 — unlike a Simple range, which wraps at line ends.
        assert!(matches!(selection_type_for_click(1, true), SelectionType::Block));
        assert!(matches!(selection_type_for_click(2, true), SelectionType::Block)); // modifier wins over count
        assert!(matches!(selection_type_for_click(2, false), SelectionType::Semantic));
        let block = SelectionRange::new(
            Point::new(Line(0), Column(2)),
            Point::new(Line(2), Column(5)),
            true,
        );
        // Inside the column band on an interior row → selected.
        assert!(in_selection(&block, 1, 3));
        assert!(in_selection(&block, 2, 5));
        // Outside the column band, even on a spanned row → NOT selected (rectangular).
        assert!(!in_selection(&block, 1, 1));
        assert!(!in_selection(&block, 0, 6));
        assert!(!in_selection(&block, 3, 3)); // below the block
    }

    #[test]
    fn multi_click_counting_and_granularity() {
        assert_eq!(next_click_count(0, false, 0), 1); // first click
        assert_eq!(next_click_count(1, true, 100), 2); // double
        assert_eq!(next_click_count(2, true, 100), 3); // triple
        assert_eq!(next_click_count(3, true, 100), 1); // 4th wraps to char
        assert_eq!(next_click_count(1, false, 100), 1); // different cell restarts
        assert_eq!(next_click_count(1, true, 500), 1); // too slow restarts
        assert!(matches!(selection_type_for(1), SelectionType::Simple));
        assert!(matches!(selection_type_for(2), SelectionType::Semantic));
        assert!(matches!(selection_type_for(3), SelectionType::Lines));
    }

    #[test]
    fn scroll_offset_clamps_both_ends() {
        // Down grows toward max (last line), never past it.
        assert_eq!(scroll_offset(0, 3, true, 10), 3);
        assert_eq!(scroll_offset(9, 3, true, 10), 10);
        assert_eq!(scroll_offset(10, 3, true, 10), 10);
        // Up shrinks toward 0, never below.
        assert_eq!(scroll_offset(5, 3, false, 10), 2);
        assert_eq!(scroll_offset(2, 3, false, 10), 0);
        // A body that fits (max 0) never scrolls.
        assert_eq!(scroll_offset(0, 3, true, 0), 0);
    }

    #[test]
    fn fallback_shaping_targets_wide_scripts() {
        // Fallback-prone scripts a monospace font usually lacks → force Advanced shaping.
        for c in ['你', '好', '世', '界', '日', '本', '語', '한', '국', '어', '∑', '√', '≠', '😀', '🚀', '✅'] {
            assert!(needs_fallback_shaping(c), "{c:?} should need fallback");
        }
        // Ordinary text and glyphs a coding / Nerd font covers stay on the fast path (so the
        // ligature-off default is preserved for normal prompts): ASCII, box-drawing, block
        // elements, and Private-Use-Area Powerline glyphs.
        for c in ['a', 'Z', '0', '=', '>', '!', '-', ' ', '│', '─', '█', '▓', '\u{E0B0}', '\u{F001}'] {
            assert!(!needs_fallback_shaping(c), "{c:?} should not need fallback");
        }
    }

    #[test]
    fn pane_band_clips_to_grid() {
        // Grid band is [grid_top=30, grid_bottom=630].
        let (gt, gb) = (30.0, 630.0);
        // A pane fully inside the band keeps its own extent.
        assert_eq!(pane_band(30.0, 300.0, gt, gb), (30.0, 30.0, 330.0));
        assert_eq!(pane_band(330.0, 300.0, gt, gb), (330.0, 330.0, 630.0));
        // A pane extending past the band clips to it (a top/bottom overlay covers the rest), but
        // its row-0 origin (vp_y) is unchanged so rows stay aligned.
        let (vp_y, ct, cb) = pane_band(0.0, 700.0, gt, gb);
        assert_eq!(vp_y, 0.0);
        assert_eq!((ct, cb), (30.0, 630.0));
    }

    #[test]
    fn nested_layout_rects_and_dividers() {
        let approx = |a: f32, b: f32| (a - b).abs() < 0.01;
        let region = PaneRect { x: 0.0, y: 0.0, w: 402.0, h: 200.0 };
        // A column split (2 leaves) over width 402, divider 2 → usable 400, each 200 wide, full
        // height; the second starts past the 2px gap.
        let cols = Layout::Split { dir: SplitDir::Vertical, ratios: equal_ratios(2), kids: vec![Layout::Leaf(0), Layout::Leaf(1)] };
        let mut r = Vec::new();
        layout_rects(&cols, region, 2.0, &mut r);
        assert!(approx(r[0].x, 0.0) && approx(r[0].w, 200.0) && approx(r[0].h, 200.0));
        assert!(approx(r[1].x, 202.0) && approx(r[1].w, 200.0));

        // Nest: split the right column into two rows. Leaves are [left, top-right, bottom-right].
        let nested = Layout::Split {
            dir: SplitDir::Vertical,
            ratios: equal_ratios(2),
            kids: vec![
                Layout::Leaf(0),
                Layout::Split { dir: SplitDir::Horizontal, ratios: equal_ratios(2), kids: vec![Layout::Leaf(1), Layout::Leaf(2)] },
            ],
        };
        assert_eq!(nested.leaves(), vec![0, 1, 2]);
        assert_eq!(nested.leaf_count(), 3);
        let mut r = Vec::new();
        layout_rects(&nested, region, 2.0, &mut r);
        // Left leaf spans the full height; the two right leaves share the right column's height.
        assert!(approx(r[0].h, 200.0));
        assert!(approx(r[1].x, 202.0) && approx(r[1].y, 0.0) && approx(r[1].h, 99.0));
        assert!(approx(r[2].x, 202.0) && approx(r[2].y, 101.0) && approx(r[2].h, 99.0));
        // Dividers: the outer vertical rule (full height) and the inner horizontal rule (only
        // across the right column).
        let mut divs = Vec::new();
        let mut path = Vec::new();
        layout_dividers(&nested, region, 2.0, &mut path, &mut divs);
        assert_eq!(divs.len(), 2);
        let vert = divs.iter().find(|d| d.vertical).unwrap();
        assert!(approx(vert.rect.x, 200.0) && approx(vert.rect.h, 200.0) && vert.path.is_empty());
        let horiz = divs.iter().find(|d| !d.vertical).unwrap();
        assert!(approx(horiz.rect.x, 202.0) && approx(horiz.rect.w, 200.0) && approx(horiz.rect.y, 99.0));
        assert_eq!(horiz.path, vec![1]); // inside the right child
    }

    #[test]
    fn split_leaf_nests_and_extends() {
        // Splitting the lone root wraps it in a column of two.
        let mut l = Layout::Leaf(0);
        l.split_leaf(&l.leaf_path(0).unwrap(), SplitDir::Vertical, 1);
        assert_eq!(l.leaves(), vec![0, 1]);
        assert!(matches!(&l, Layout::Split { dir: SplitDir::Vertical, kids, .. } if kids.len() == 2));
        // Splitting the right leaf the SAME way extends that column to three siblings.
        l.split_leaf(&l.leaf_path(1).unwrap(), SplitDir::Vertical, 2);
        assert_eq!(l.leaves(), vec![0, 1, 2]);
        assert!(matches!(&l, Layout::Split { kids, .. } if kids.len() == 3));
        // Splitting a leaf the OTHER way nests: leaf 2 becomes a row of [2, 3].
        l.split_leaf(&l.leaf_path(2).unwrap(), SplitDir::Horizontal, 3);
        assert_eq!(l.leaves(), vec![0, 1, 2, 3]);
        if let Layout::Split { kids, .. } = &l {
            assert!(matches!(&kids[2], Layout::Split { dir: SplitDir::Horizontal, kids, .. } if kids.len() == 2));
        } else {
            panic!("expected a split at the root");
        }
    }

    #[test]
    fn pane_extents_and_divider_drag() {
        let approx = |a: f32, b: f32| (a - b).abs() < 0.01;
        // Equal ratios reduce exactly to the old even split: 2 panes, width 202, divider 2 →
        // usable 200, each 100, offsets 0 and 102 (the second past the divider gap).
        let ext = pane_extents(&equal_ratios(2), 202.0, 2.0);
        assert!(approx(ext[0].0, 0.0) && approx(ext[0].1, 100.0));
        assert!(approx(ext[1].0, 102.0) && approx(ext[1].1, 100.0));
        // Uneven ratios split the usable space proportionally (0.25 / 0.75 of 200 = 50 / 150).
        let ext = pane_extents(&[0.25, 0.75], 202.0, 2.0);
        assert!(approx(ext[0].1, 50.0) && approx(ext[1].0, 52.0) && approx(ext[1].1, 150.0));

        // Dragging the divider to 0.3 makes pane 0 = 0.3, pane 1 = 0.7 (their sum is preserved).
        let r = adjust_divider(&equal_ratios(2), 0, 0.3);
        assert!(approx(r[0], 0.3) && approx(r[1], 0.7));
        // Each pane keeps at least PANE_MIN_FRAC — dragging past the edge clamps.
        let r = adjust_divider(&equal_ratios(2), 0, 0.0);
        assert!(approx(r[0], PANE_MIN_FRAC) && approx(r[1], 1.0 - PANE_MIN_FRAC));
        // With three panes, only the dragged pair (1,2) moves; pane 0 stays put.
        let r = adjust_divider(&equal_ratios(3), 1, 0.8);
        assert!(approx(r[0], 1.0 / 3.0));
        assert!(approx(r[0] + r[1], 0.8)); // the boundary sits at 0.8
        assert!(approx(r[0] + r[1] + r[2], 1.0)); // ratios still sum to 1
    }

    #[test]
    fn man_search_matches_and_cycles() {
        let lines: Vec<String> = ["NAME", "  grep - print lines", "SYNOPSIS", "  grep [OPTIONS]", "DESCRIPTION"]
            .iter().map(|s| s.to_string()).collect();
        // Case-insensitive substring; empty query matches nothing.
        assert_eq!(man_matches(&lines, "grep"), vec![1, 3]);
        assert_eq!(man_matches(&lines, "SYNOPSIS"), vec![2]);
        assert_eq!(man_matches(&lines, "sis"), vec![2]); // case-insensitive
        assert!(man_matches(&lines, "").is_empty());
        assert!(man_matches(&lines, "zzz").is_empty());

        // n/N cycle relative to the current scroll, wrapping at both ends.
        let m = man_matches(&lines, "grep"); // [1, 3]
        assert_eq!(man_next_match(&m, 0, true), Some(1));  // first below top
        assert_eq!(man_next_match(&m, 1, true), Some(3));  // next after a match
        assert_eq!(man_next_match(&m, 3, true), Some(1));  // wrap to first
        assert_eq!(man_next_match(&m, 3, false), Some(1)); // prev before 3
        assert_eq!(man_next_match(&m, 1, false), Some(3)); // wrap to last
        assert_eq!(man_next_match(&[], 0, true), None);    // no matches
    }

    #[test]
    fn semantic_selection_grabs_the_word() {
        let (mut term, _r, _a) = proxy_term(20, 2);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"hello world");
        // A double-click (word) selection anchored inside "hello".
        term.selection = Some(Selection::new(
            SelectionType::Semantic,
            Point::new(Line(0), Column(2)),
            Side::Left,
        ));
        assert_eq!(term.selection_to_string().as_deref(), Some("hello"));
    }

    #[test]
    fn strip_prompt_extracts_the_command() {
        // Powerlevel10k-style glyph prompt.
        assert_eq!(strip_prompt("❯ du -sh bin"), "du -sh bin");
        assert_eq!(strip_prompt("~/repo ❯ git status"), "git status");
        // Classic sigils.
        assert_eq!(strip_prompt("user@host:~$ ls -la"), "ls -la");
        assert_eq!(strip_prompt("root# whoami"), "whoami");
        // No recognizable prompt → whole (trimmed) row.
        assert_eq!(strip_prompt("   just text  "), "just text");
        // Empty prompt (nothing typed) → empty command.
        assert_eq!(strip_prompt("❯ "), "");
    }

    // --- tmux (enhance views, man panel, preview under a multiplexer) ---

    /// A 40×3 terminal on the alternate screen, drawn the way tmux draws a vertical split:
    /// a left pane running `vim` behind a `❯` prompt, a border, and the right pane's `%`
    /// prompt with `du` typed and the cursor after it.
    fn tmux_split_term() -> Term<VoidListener> {
        let mut parser: Processor = Processor::new();
        let mut term = Term::new(TermConfig::default(), &TermSize::new(40, 3), VoidListener);
        parser.advance(&mut term, "\x1b[?1049h❯ vim notes   │% du".as_bytes());
        term
    }

    #[test]
    fn prompt_command_reads_the_tmux_pane_from_its_left_edge() {
        let term = tmux_split_term();
        let pane = TmuxPane { cwd: "/repo".into(), left: 15, busy: false };
        assert_eq!(prompt_command(&term, &Theme::default(), None, Some(&pane)), "du");
        // Read from column 0 the left pane's prompt wins the heuristic — the reason the
        // pane offset is asked for at all.
        let snap = build_snapshot(&term, &Theme::default(), CursorStyle::Block, true);
        assert_eq!(command_from_grid(&snap), "vim notes   │% du");
    }

    #[test]
    fn prompt_command_refuses_the_alt_screen_without_a_tmux_pane() {
        let term = tmux_split_term();
        // A real full-screen app (no tmux client in the foreground): no prompt to read.
        assert_eq!(prompt_command(&term, &Theme::default(), None, None), "");
        // vim inside the pane, or copy mode: the pane has no prompt either.
        let busy = TmuxPane { cwd: "/repo".into(), left: 15, busy: true };
        assert_eq!(prompt_command(&term, &Theme::default(), None, Some(&busy)), "");
        // A cursor left of the pane (stale offset) reads nothing rather than garbage.
        let past = TmuxPane { cwd: "/repo".into(), left: 39, busy: false };
        assert_eq!(prompt_command(&term, &Theme::default(), None, Some(&past)), "");
    }

    #[test]
    fn prompt_command_without_tmux_is_unchanged() {
        let mut parser: Processor = Processor::new();
        let mut term = Term::new(TermConfig::default(), &TermSize::new(40, 3), VoidListener);
        parser.advance(&mut term, "❯ du -sh".as_bytes());
        assert_eq!(prompt_command(&term, &Theme::default(), None, None), "du -sh");
    }

    #[test]
    fn parse_tmux_clients_picks_the_foreground_client() {
        let out = "111\t0\t0\t0\t/home/a\n\
                   222\t81\t0\t0\t/home/b/with\ttab\n\
                   333\t0\t1\t0\t/x\n\
                   444\t0\t0\t1\t/y\n";
        assert_eq!(
            parse_tmux_clients(out, 222),
            Some(TmuxPane { cwd: "/home/b/with\ttab".into(), left: 81, busy: false })
        );
        assert!(parse_tmux_clients(out, 333).unwrap().busy, "alternate_on");
        assert!(parse_tmux_clients(out, 444).unwrap().busy, "pane_in_mode");
        assert_eq!(parse_tmux_clients(out, 999), None);
        assert_eq!(parse_tmux_clients("garbage\n", 111), None);
    }

    #[test]
    fn stat_tpgid_counts_fields_after_the_comm() {
        // Shape observed for a real client; `comm` holds a space and a colon.
        let s = "2027338 (tmux: client) S 2027336 2027338 2027338 34825 2027338 4194560 0";
        assert_eq!(stat_tpgid(s), Some(2027338));
        // A comm with a `)` in it must not shift the count.
        assert_eq!(stat_tpgid("7 (a) b) S 1 7 7 34816 42 0"), Some(42));
        // No controlling terminal: tpgid is -1.
        assert_eq!(stat_tpgid("9 (kthreadd) S 0 0 0 0 -1 0"), None);
        assert_eq!(stat_tpgid("nonsense"), None);
    }

    #[test]
    fn tmux_socket_resolves_like_tmux() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let p = std::path::PathBuf::from;
        assert_eq!(tmux_socket(&a(&["tmux"]), None, 1000), p("/tmp/tmux-1000/default"));
        assert_eq!(tmux_socket(&a(&["tmux", "-L", "w"]), None, 1000), p("/tmp/tmux-1000/w"));
        assert_eq!(tmux_socket(&a(&["tmux", "-Lw"]), None, 1000), p("/tmp/tmux-1000/w"));
        // Clustered flags, and -f's argument skipped rather than read as an option.
        assert_eq!(
            tmux_socket(&a(&["tmux", "-f", "/dev/null", "-uL", "w", "attach"]), None, 7),
            p("/tmp/tmux-7/w")
        );
        // -S wins over -L, in either order.
        assert_eq!(tmux_socket(&a(&["tmux", "-S", "/s", "-L", "w"]), None, 1), p("/s"));
        assert_eq!(tmux_socket(&a(&["tmux", "-L", "w", "-S/s"]), None, 1), p("/s"));
        // $TMUX_TMPDIR, and an empty one falls back to /tmp.
        assert_eq!(tmux_socket(&a(&["tmux"]), Some("/run/u"), 5), p("/run/u/tmux-5/default"));
        assert_eq!(tmux_socket(&a(&["tmux"]), Some(""), 5), p("/tmp/tmux-5/default"));
        // Options after the command belong to the command (`new -s x`), not to tmux.
        assert_eq!(
            tmux_socket(&a(&["tmux", "new", "-s", "x", "-L", "no"]), None, 5),
            p("/tmp/tmux-5/default")
        );
    }

    // --- ps enhancement 1a (spec-ps-native-1a.md) ---
    #[test]
    fn repair_restores_tty_truncated_kernel_bracket() {
        // A long kernel thread the tty cut mid-name (no closing `]`) → `]` restored so the
        // decorator's `is_kernel_command` folds it.
        let cut = "root  3  0.0  0.0  0  0  ?  I<  12:03  0:00 [kworker/R-rcu_g";
        let repaired = repair_truncated_kernel(cut);
        assert!(repaired.ends_with(']'));
        assert!(sampa_ps_decorate::is_kernel_command(
            repaired.rsplit("0:00 ").next().unwrap()
        ));
        // Already-closed kernel thread → untouched (borrowed, no realloc).
        let ok = "root  2  0.0  0.0  0  0  ?  S  12:03  0:00 [kthreadd]";
        assert!(matches!(repair_truncated_kernel(ok), std::borrow::Cow::Borrowed(_)));
        // A normal (non-bracketed) command that happens to be cut → never gets a stray `]`.
        let user = "mpb  99  1.0  0.5  1000  500  pts/0  S  12:03  0:00 /usr/bin/some-long-pa";
        assert!(matches!(repair_truncated_kernel(user), std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn heat_band_follows_spec_7() {
        let fg = [10, 20, 30];
        let muted = [1, 2, 3];
        // Elided zero → muted, regardless of value.
        assert_eq!(heat_band(0.0, true, false, fg, muted), muted);
        // Bands: <1 fg · 1–5 green · 5–10 yellow · >10 red.
        assert_eq!(heat_band(0.4, false, false, fg, muted), fg);
        assert_eq!(heat_band(2.2, false, false, fg, muted), HEAT_GREEN);
        assert_eq!(heat_band(8.7, false, false, fg, muted), HEAT_YELLOW);
        assert_eq!(heat_band(42.0, false, false, fg, muted), HEAT_RED);
        // NO_COLOR suppresses the band (keeps fg) but not the elided-zero muting.
        assert_eq!(heat_band(42.0, false, true, fg, muted), fg);
        assert_eq!(heat_band(0.0, true, true, fg, muted), muted);
    }

    #[test]
    fn ps_sort_orders_by_key() {
        let row = |pid: &str, cpu: f32, mem: f32| sampa_ps_decorate::QuietRow {
            pid: pid.to_string(),
            user: "u".into(),
            cpu: "–".into(),
            mem: "–".into(),
            rss: "–".into(),
            rss_kb: 0,
            start: "12:03".into(),
            command: "c".into(),
            cpu_val: cpu,
            mem_val: mem,
        };
        // printed order: pid 30 (cpu 5), pid 10 (cpu 9), pid 20 (cpu 1).
        let rows = vec![row("30", 5.0, 2.0), row("10", 9.0, 1.0), row("20", 1.0, 8.0)];
        assert_eq!(ps_sort_order(&rows, PsSort::Order), vec![0, 1, 2]);
        assert_eq!(ps_sort_order(&rows, PsSort::Cpu), vec![1, 0, 2]); // 9,5,1
        assert_eq!(ps_sort_order(&rows, PsSort::Mem), vec![2, 0, 1]); // 8,2,1
        assert_eq!(ps_sort_order(&rows, PsSort::Pid), vec![1, 2, 0]); // 10,20,30
    }

    /// A `QuietRow`, for the flat-table selection tests.
    fn ps_row(pid: &str, cpu: f32, mem: f32) -> sampa_ps_decorate::QuietRow {
        sampa_ps_decorate::QuietRow {
            pid: pid.to_string(),
            user: "u".into(),
            cpu: "–".into(),
            mem: "–".into(),
            rss: "–".into(),
            rss_kb: 0,
            start: "12:03".into(),
            command: "c".into(),
            cpu_val: cpu,
            mem_val: mem,
        }
    }

    #[test]
    fn the_flat_selection_stops_at_both_ends() {
        // No wrapping: a table is a list with two ends, not a ring. `k` composes a `kill`
        // for whatever is selected, so a key meaning "one further down" must never move
        // the selection the length of the table.
        let n = 5;
        let page = 3;
        assert_eq!(ps_step(0, n, page, PsStep::Up), 0, "up from the top stays");
        assert_eq!(ps_step(4, n, page, PsStep::Down), 4, "down from the bottom stays");
        assert_eq!(ps_step(0, n, page, PsStep::PageUp), 0);
        assert_eq!(ps_step(4, n, page, PsStep::PageDown), 4);

        assert_eq!(ps_step(2, n, page, PsStep::Up), 1);
        assert_eq!(ps_step(2, n, page, PsStep::Down), 3);
        assert_eq!(ps_step(3, n, page, PsStep::PageUp), 0, "a short page clamps, not wraps");
        assert_eq!(ps_step(1, n, page, PsStep::PageDown), 4);
        assert_eq!(ps_step(2, n, page, PsStep::First), 0);
        assert_eq!(ps_step(2, n, page, PsStep::Last), 4);

        // An empty table has no row to select, and a stale selection left over from a
        // longer one is pulled back in range rather than indexing past the end.
        for step in [PsStep::Up, PsStep::Down, PsStep::PageUp, PsStep::PageDown, PsStep::First, PsStep::Last] {
            assert_eq!(ps_step(0, 0, page, step), 0, "{step:?} on an empty table");
            // Whatever the step means, it lands on a row that exists — a selection left
            // over from a longer table never indexes past the end of a shorter one.
            assert!(ps_step(99, n, page, step) < n, "{step:?} from a stale selection");
        }
        // `Up` from a stale selection is the one that needs the final clamp: 99 - 1 is
        // still past the end, so without it the caret would point at nothing.
        assert_eq!(ps_step(99, n, page, PsStep::Up), 4);
    }

    #[test]
    fn the_window_moves_only_as_far_as_it_must() {
        // Minimal scroll, not recentring: this table runs to hundreds of rows and is read
        // by scanning, so the view must not jump half a screen on every arrow key.
        let (visible, total) = (10, 100);
        assert_eq!(scroll_into_view(5, 0, visible, total), 0, "already in view — do not move");
        assert_eq!(scroll_into_view(9, 0, visible, total), 0, "the last visible row is in view");
        assert_eq!(scroll_into_view(10, 0, visible, total), 1, "one past the end scrolls by one");
        assert_eq!(scroll_into_view(11, 1, visible, total), 2);
        assert_eq!(scroll_into_view(4, 10, visible, total), 4, "scrolling back shows it at the top");
        assert_eq!(scroll_into_view(50, 0, visible, total), 41, "a jump shows it at the bottom");

        // Never a gap at the bottom: the last page is full even when the selection is the
        // very last row, and a window start left beyond the end is pulled back.
        assert_eq!(scroll_into_view(99, 0, visible, total), 90);
        assert_eq!(scroll_into_view(99, 95, visible, total), 90);
        assert_eq!(scroll_into_view(0, 95, visible, total), 0);

        // Degenerate shapes answer 0 rather than panicking on the subtraction.
        assert_eq!(scroll_into_view(0, 0, 0, total), 0);
        assert_eq!(scroll_into_view(0, 0, visible, 0), 0);
        assert_eq!(scroll_into_view(3, 0, visible, 4), 0, "fewer rows than the window");
    }

    #[test]
    fn a_re_sort_carries_the_selection_with_its_process() {
        // The defect this guards: `ps_sel` is a position in the *displayed* order, and
        // `c`/`m`/`p` reorder the table without re-running `ps`. Holding the position
        // across a re-sort leaves the selection on a different process — and `k` composes
        // a `kill` for whatever is selected, `y` copies its pid. Same shape as the
        // disk-usage marker drifting across a relayout.
        let rows = vec![ps_row("30", 5.0, 2.0), ps_row("10", 9.0, 1.0), ps_row("20", 1.0, 8.0)];

        // Printed order; the user selects position 2, which is pid 20.
        let printed = ps_sort_order(&rows, PsSort::Order);
        let sel = 2usize;
        let picked = printed[sel];
        assert_eq!(rows[picked].pid, "20");

        // Sort by CPU: pid 20 is the slowest, so it is still last here — pick a sort that
        // actually moves it, or the test proves nothing.
        let by_mem = ps_sort_order(&rows, PsSort::Mem); // 8, 2, 1 -> pid 20, 30, 10
        assert_ne!(by_mem[sel], picked, "the position must genuinely come to mean another process");
        assert_eq!(rows[by_mem[sel]].pid, "10", "holding the position would select pid 10");

        let moved = ps_resel(&by_mem, Some(picked));
        assert_eq!(moved, 0);
        assert_eq!(rows[by_mem[moved]].pid, "20", "still on the process the user chose");

        // And back again, by the same route.
        let back = ps_sort_order(&rows, PsSort::Order);
        assert_eq!(rows[back[ps_resel(&back, Some(picked))]].pid, "20");

        // Nothing selected (a group header in the inspector, or an empty table) lands on
        // the first row rather than leaving a stale index behind.
        assert_eq!(ps_resel(&by_mem, None), 0);
        assert_eq!(ps_resel(&by_mem, Some(99)), 0, "a row that is gone drops to the top");
        assert_eq!(ps_resel(&[], Some(0)), 0);
    }

    #[test]
    fn a_process_name_is_cleaned_before_it_reaches_another_program() {
        // `ps` output is not trustworthy input: a process controls its own `argv[0]`, and
        // whatever it puts there is what this hands to `whatis`.
        assert_eq!(whatis_name("/usr/lib/systemd/systemd --user").as_deref(), Some("systemd"));
        assert_eq!(whatis_name("zsh").as_deref(), Some("zsh"));
        // A login shell prints as `-zsh`. `whatis` reads a leading dash as an option and
        // the whole batch dies with "invalid option -- 'z'" — observed, which is why the
        // `--` terminator alone is not enough.
        assert_eq!(whatis_name("-zsh").as_deref(), Some("zsh"));
        // `ps` prints some daemons as `name: status`, and kernel threads bracketed.
        assert_eq!(whatis_name("avahi-daemon: running [sampa]").as_deref(), Some("avahi-daemon"));
        // A kernel thread has no manual page, and a basename of `[kworker/13:2]` would be
        // `13` — a lookup for nothing. Refused rather than asked about.
        assert_eq!(whatis_name("[kworker/13:2]"), None);
        assert_eq!(whatis_name("[kthreadd]"), None);

        // Anything with a character a command name never has is refused outright rather
        // than quoted or escaped — nothing downstream has to be careful.
        for hostile in [
            "sh -c 'rm -rf /'",
            "foo;rm",
            "foo|bar",
            "foo$(id)",
            "foo`id`",
            "foo&",
            "foo>out",
            "foo\\\\bar",
            "foo\"bar",
            "foo'bar",
            "foo*",
            "näme",
        ] {
            let got = whatis_name(hostile);
            assert!(
                got.as_deref().is_none_or(|n| n
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))),
                "{hostile:?} produced {got:?}"
            );
        }
        assert_eq!(whatis_name(""), None);
        assert_eq!(whatis_name("   "), None);
        assert_eq!(whatis_name("-"), None, "a bare dash leaves nothing");
        assert_eq!(whatis_name(&"a".repeat(65)), None, "absurdly long names are refused");
        assert_eq!(whatis_name(&"a".repeat(64)).as_deref(), Some("a".repeat(64).as_str()));
    }

    #[test]
    fn the_kernels_name_is_preferred_over_the_truncated_command() {
        // The reason the column works at all. `ps aux` cuts `COMMAND` to the terminal
        // width, so `/usr/lib/systemd/systemd` arrives as `/usr/lib/syst` and its
        // "basename" is `syst` — a lookup for nothing. Observed before this: at the width
        // a default window gives, nearly every row was undescribable from the text alone,
        // and three different daemons all read `/usr/lib/syst`.
        assert_eq!(whatis_name("/usr/lib/syst").as_deref(), Some("syst"), "the trap");

        // A pid that cannot be one is refused before it reaches the filesystem.
        assert_eq!(comm_name("notapid"), None);
        assert_eq!(comm_name(""), None);
        assert_eq!(comm_name("../../etc/passwd"), None, "no path traversal through the pid");
        assert_eq!(comm_name("12345678"), None, "longer than any real pid");

        // With no readable `/proc` entry the command's basename is still the answer, so a
        // row whose process has exited keeps whatever the text can give.
        assert_eq!(lookup_name("0", "/usr/bin/zsh --login").as_deref(), Some("zsh"));
        assert_eq!(lookup_name("notapid", "-zsh").as_deref(), Some("zsh"));
        assert_eq!(lookup_name("0", "[kworker/1:2]"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pid_shaped_like_a_path_cannot_reach_outside_proc() {
        // The digits-only check is not redundant with "the read will fail anyway". A pid
        // comes from scrollback text, `/proc/<pid>/comm` is built by interpolation, and
        // `..` in that slot escapes `/proc` — `/proc/../tmp/x` *is* `/tmp/x`. The read
        // only fails for the traversals that happen to land on nothing; this one lands on
        // a real file, so without the guard it would be read and shown as a process name.
        let dir = std::env::temp_dir().join(format!("sampa-comm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("comm"), "notaprocess\n").unwrap();

        let escape = format!("..{}", dir.join("x").parent().unwrap().display());
        // Sanity: the path this pid would build really does resolve to the planted file,
        // so the assertion below is about the guard and not about a broken path.
        let built = std::path::PathBuf::from(format!("/proc/{escape}/comm"));
        assert_eq!(
            std::fs::read_to_string(&built).ok().as_deref().map(str::trim),
            Some("notaprocess"),
            "the traversal reaches the planted file: {built:?}"
        );
        assert_eq!(comm_name(&escape), None, "the guard refuses it before the read");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_live_pid_is_named_by_the_kernel_not_by_the_text() {
        // pid 1 exists on any Linux that can run this test, and its command text here is
        // deliberately the truncation that defeats `whatis_name`.
        let from_text = whatis_name("/usr/lib/syst");
        let from_proc = lookup_name("1", "/usr/lib/syst");
        assert_eq!(from_text.as_deref(), Some("syst"));
        assert!(from_proc.is_some(), "pid 1 should name itself");
        assert_ne!(from_proc, from_text, "the kernel's name must win over the cut text");
        // Whatever it is called here (systemd, init, …), it is a plain name fit to pass on.
        let n = from_proc.unwrap();
        assert!(n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-')));
    }

    #[test]
    fn whatis_output_is_keyed_by_name_not_by_position() {
        // Two properties of the real output, both measured rather than assumed:
        //   * it comes back sorted, not in the order asked — `zsh bash node` answers
        //     bash, node, zsh. Zipping by position would caption the wrong processes.
        //   * a name can answer several times, once per manual section. The first wins,
        //     which is section 1 — the executable, and so the right one for a process.
        let out = "\
bash (1)             - GNU Bourne-Again SHell
node (1)             - server-side JavaScript runtime
passwd (1)           - change user password
passwd (1ssl)        - OpenSSL application commands
passwd (5)           - the password file
zsh (1)              - the Z shell
";
        let m = parse_whatis(out);
        assert_eq!(m.get("zsh").map(String::as_str), Some("the Z shell"));
        assert_eq!(m.get("bash").map(String::as_str), Some("GNU Bourne-Again SHell"));
        assert_eq!(
            m.get("passwd").map(String::as_str),
            Some("change user password"),
            "section 1 wins, not the last line seen"
        );

        // Aliased pages list several names before the section.
        let aliased = parse_whatis("gunzip, zcat (1)     - compress or expand files\n");
        assert_eq!(aliased.get("gunzip").map(String::as_str), Some("compress or expand files"));
        assert_eq!(aliased.get("zcat").map(String::as_str), Some("compress or expand files"));

        // A page with no summary says so; an empty column is better than that string.
        assert!(parse_whatis("containerd (8)       - (unknown subject)\n").is_empty());
        // Noise, and `whatis`'s own "nothing appropriate" line, carry no " - " separator.
        assert!(parse_whatis("notathing: nothing appropriate.\n").is_empty());
        assert!(parse_whatis("").is_empty());
    }

    #[test]
    fn the_description_column_yields_before_the_command_does() {
        // COMMAND is what a row is identified by, so DESC is the one that gives way.
        // Well past three times the cap, so a missing cap would show: a third of 300 is
        // 100. (120 would not prove it — a third of that *is* the cap.)
        let (cmd, desc) = desc_split(300);
        assert_eq!(desc, PS_DESC_MAX, "a wide table caps DESC rather than letting it sprawl");
        assert_eq!(cmd + 1 + desc, 300, "the split spends the whole budget");
        assert!(cmd > desc, "COMMAND keeps the larger share");
        assert_eq!(
            desc_split(3 * PS_DESC_MAX + 1).1,
            PS_DESC_MAX,
            "the cap binds from here up — one past three times it, because the separator \
             comes out of the budget before the third is taken"
        );

        // A third of what is spare, while that is under the cap.
        let (cmd, desc) = desc_split(60);
        assert_eq!((cmd, desc), (40, 19));

        // The narrowest budget that still draws a column, and the one below it. Both sit
        // one higher than three times the floor, for the same reason as the cap above.
        assert_eq!(desc_split(3 * PS_DESC_MIN + 1), (2 * PS_DESC_MIN, PS_DESC_MIN));
        let narrow = 3 * PS_DESC_MIN;
        assert_eq!(
            desc_split(narrow),
            (narrow, 0),
            "with no room to say anything, DESC is dropped and COMMAND gets the lot"
        );

        // Across every width: the budget is spent exactly *including the space between the
        // columns*, a drawn DESC is never too thin to read, and COMMAND always keeps the
        // larger share. That last one is why no separate COMMAND floor is needed.
        //
        // The first of these is the one that matters. Drop the `- 1` from `desc_split` and
        // it is the assertion that goes red; the panel wraps on word boundaries, so without
        // it a full-width row throws its last word onto the next line.
        for budget in 0..400 {
            let (cmd, desc) = desc_split(budget);
            let sep = usize::from(desc > 0);
            assert_eq!(cmd + sep + desc, budget, "budget {budget} must be spent exactly");
            assert!(desc == 0 || desc >= PS_DESC_MIN, "budget {budget} drew a DESC too thin to read");
            assert!(cmd >= desc, "budget {budget} gave DESC the larger share");
        }
    }

    #[test]
    fn a_full_width_ps_row_fits_the_panel_exactly() {
        // The bug 0.20.1 fixes, stated as the renderer states it. `ps_render_quiet` lays a
        // row out as the fixed columns, then COMMAND padded to `cmd_pad`, then one space,
        // then the description — and `cmd_pad` is clamped up to `cmd_budget`, so the widest
        // row the table can produce is exactly that sum. It must not exceed `cols`.
        //
        // Worked from the width this was caught at: a 111-column window, 7-digit PIDs,
        // 8-character user names, bars on. `fixed` is then 59.
        let fixed = 59;
        for cols in 100..200usize {
            let spare = cols.saturating_sub(fixed).max(8);
            let (cmd_budget, desc_w) = desc_split(spare);
            let cmd_budget = cmd_budget.max(8);
            // `cmd_pad` is `.clamp("COMMAND".len(), cmd_budget)`, so this is its ceiling —
            // reached whenever any command is long enough to be cut, which on a real
            // machine is almost every time.
            let widest = fixed + cmd_budget + usize::from(desc_w > 0) + desc_w;
            assert!(
                widest <= cols,
                "at {cols} cols a full-width row came to {widest} — it would wrap"
            );
            // And the header, which carries its own label rather than the data's width.
            let header = fixed + cmd_budget + if desc_w == 0 { 0 } else { " DESCRIPTION".len() };
            assert!(header <= cols, "at {cols} cols the header came to {header}");
        }
    }

    #[test]
    fn the_kernel_summary_is_the_last_stop_and_selects_no_process() {
        // The summary sits below the last row and states how many kernel threads were
        // folded and how to unfold them (spec §4). A selection that stopped at the last
        // *process* would pin the window one line short of it, making it unreachable —
        // which is how this was caught: `End` showed `505-521/522` with line 522 off
        // screen and no key able to reach it.
        let rows = 3;
        let total = rows + 1; // three processes, then the summary
        let page = 2;
        assert_eq!(ps_step(0, total, page, PsStep::Last), 3, "End reaches the summary");
        assert_eq!(ps_step(2, total, page, PsStep::Down), 3);
        assert_eq!(ps_step(3, total, page, PsStep::Down), 3, "and stops there");
        assert_eq!(ps_step(3, total, page, PsStep::Up), 2, "and steps back off it");

        // Without a summary line the last row is the last stop.
        assert_eq!(ps_step(0, rows, page, PsStep::Last), 2);

        // Landing on it selects no process: the flat lookup is `order.get(sel)`, and the
        // summary's index is one past the end of the order, so `y`/`Y`/`k` find nothing
        // to act on — the same answer a group header gives in the 1c inspector.
        let order = [2usize, 0, 1];
        assert_eq!(order.get(3).copied(), None, "the summary indexes past the order");
        assert_eq!(order.get(2).copied(), Some(1), "the last row still resolves");
    }

    #[test]
    fn fmt_kib_scales() {
        assert_eq!(fmt_kib(512), "512K");
        assert_eq!(fmt_kib(2048), "2.0M");
        assert_eq!(fmt_kib(3 * 1024 * 1024), "3.0G");
        assert_eq!(fmt_kib(5 * 1024 * 1024 * 1024), "5.0T");
    }

    #[test]
    fn trunc_tail_keeps_the_right() {
        // Short strings pass through unchanged.
        assert_eq!(trunc_tail("/boot/efi", 18), "/boot/efi");
        assert_eq!(trunc_tail("/home/mpb", 9), "/home/mpb");
        // Overlong: keep the tail (mount paths read from the right) behind an ellipsis, and
        // never exceed the budget.
        let t = trunc_tail("/var/lib/docker/overlay2/deadbeef", 18);
        assert!(t.starts_with('…'));
        assert!(t.ends_with("deadbeef"));
        assert_eq!(t.chars().count(), 18);
    }

    #[test]
    fn load_band_thresholds() {
        // load ÷ cores ratio → colour band (spec-load-gauge.md §4).
        assert_eq!(load_band(0.3), HEAT_GREEN); // < 0.7 idle
        assert_eq!(load_band(0.7), HEAT_YELLOW); // busy
        assert_eq!(load_band(1.0), HEAT_ORANGE); // at capacity
        assert_eq!(load_band(1.49), HEAT_ORANGE);
        assert_eq!(load_band(1.5), HEAT_RED); // overloaded
        assert_eq!(load_band(4.0), HEAT_RED);
    }

    #[test]
    fn bench_workload_is_deterministic_and_sized() {
        // Reaches at least the target, is reproducible, and carries real terminal content
        // (newlines for scrolling + SGR escapes) so the throughput number is meaningful.
        let a = bench_workload(100_000);
        let b = bench_workload(100_000);
        assert_eq!(a, b, "workload must be deterministic (no RNG)");
        assert!(a.len() >= 100_000);
        assert!(a.contains(&b'\n'), "should contain line breaks (grid scrolling)");
        assert!(a.windows(2).any(|w| w == [0x1b, b'[']), "should contain SGR escapes");
    }

    #[test]
    fn bench_trend_flags_only_real_regressions() {
        // Faster or roughly-flat vs the baseline → positive/small %Δ, never flagged.
        let (pct, reg) = bench_trend(80.0, 88.0);
        assert!((pct - 10.0).abs() < 1e-9 && !reg, "+10% is an improvement");
        assert!(!bench_trend(80.0, 76.0).1, "−5% is within noise, not a regression");
        // A drop past the threshold is flagged (advisory only).
        let (pct, reg) = bench_trend(80.0, 60.0);
        assert!(pct < 0.0 && reg, "−25% is a regression");
        // A missing/zero baseline is never flagged (first run has nothing to compare).
        assert_eq!(bench_trend(0.0, 60.0), (0.0, false));
        // The Summary line carries the numbers and the right marker.
        assert!(bench_trend_line(80.0, 60.0).contains("⚠ regression"));
        assert!(bench_trend_line(80.0, 88.0).contains("✓ within noise"));
    }

    #[test]
    fn shell_integration_ships_osc133_marks() {
        for shell in ["zsh", "bash"] {
            let s = shell_integration(shell).expect("known shell");
            // Gated to Sampa, and carries all four OSC 133 marks (A prompt, B command,
            // C output, D done) that `command_at_prompt` reads for exact capture.
            assert!(s.contains("sampa-terminal"), "{shell} must gate on TERM_PROGRAM");
            for mark in ["133;A", "133;B", "133;C", "133;D"] {
                assert!(s.contains(mark), "{shell} snippet missing {mark}");
            }
            assert!(s.contains("]7;file://"), "{shell} must emit OSC 7 cwd");
        }
        // Unknown shells have no snippet (the CLI reports it and exits non-zero).
        assert!(shell_integration("fish").is_none());
    }

    #[test]
    fn shell_integration_ships_the_option_completion_fallback() {
        for (shell, registers) in [
            ("zsh", "compdef __sampa_complete_default -default-"),
            ("bash", "complete -D -F __sampa_complete_default"),
        ] {
            let s = shell_integration(shell).expect("known shell");
            // It asks this binary (found via SAMPA2_BIN, which the terminal exports) and
            // installs itself only as the default — never over a command's own completion.
            assert!(s.contains("--complete-options"), "{shell} must call --complete-options");
            assert!(s.contains("${SAMPA2_BIN:-sampa2}"), "{shell} must find the binary via SAMPA2_BIN");
            assert!(s.contains(registers), "{shell} must register as the default completion");
            assert!(s.contains("SAMPA_COMPLETE_OPTIONS:-1"), "{shell} must honour the opt-out");
        }
        // The terminal tells its shell where this binary is.
        assert!(shell_env().iter().any(|(k, v)| k == "SAMPA2_BIN" && !v.is_empty()));
    }

    /// Run the integration in a real shell, with `rc` before it, and return the `ls` alias
    /// after the first prompt. `None` when the shell isn't installed.
    fn ls_alias_after(shell: &str, rc: &str) -> Option<String> {
        let first_prompt = match shell {
            "zsh" => "for f in $precmd_functions; do $f; done",
            _ => "eval \"$PROMPT_COMMAND\"",
        };
        // `eval` per part: an alias takes effect only in what is parsed after it.
        let script = format!(
            "{rc}\neval \"$SNIPPET\"\n{first_prompt}\n{first_prompt}\necho\necho \"ALIAS:$(alias ls 2>/dev/null)\""
        );
        let args: &[&str] = if shell == "zsh" { &["-f", "-i", "-c"] } else { &["--norc", "-i", "-c"] };
        let out = std::process::Command::new(shell)
            .args(args)
            .arg(&script)
            .env("TERM_PROGRAM", "sampa-terminal")
            .env("SNIPPET", shell_integration(shell).unwrap())
            .env_remove("SAMPA_FOLDER_BADGES")
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let line = text.rsplit("ALIAS:").next()?.trim();
        Some(line.trim_start_matches("alias ").trim_start_matches("ls=").trim_matches('\'').to_string())
    }

    #[test]
    fn shell_integration_links_ls_without_replacing_the_users_own() {
        // Needs an `ls` that knows --hyperlink (GNU, uutils).
        let ls = std::process::Command::new("ls").args(["--hyperlink=auto", "-d", "/"]).output();
        if !ls.is_ok_and(|o| o.status.success()) {
            return;
        }
        for shell in ["zsh", "bash"] {
            let Some(plain) = ls_alias_after(shell, "") else { continue };
            assert_eq!(plain, "ls --hyperlink=auto", "{shell}: no alias yet");
            for (rc, want) in [
                // Extended, once, however many prompts follow.
                ("alias ls='ls --color=auto'", "ls --color=auto --hyperlink=auto"),
                // Left alone: another program, a pipeline, an explicit choice, the opt-out.
                ("alias ls='eza --icons'", "eza --icons"),
                ("alias ls='ls | cat'", "ls | cat"),
                ("alias ls='ls --hyperlink=never'", "ls --hyperlink=never"),
                ("function ls { command ls -F; }", ""),
                ("SAMPA_FOLDER_BADGES=0", ""),
            ] {
                assert_eq!(ls_alias_after(shell, rc).unwrap(), want, "{shell}: {rc}");
            }
        }
    }

    #[test]
    fn osc52_preview_labels_sanitizes_and_clips() {
        // Byte-count label (singular vs plural) and a quoted preview.
        let (label, preview) = osc52_preview("hello");
        assert_eq!(label, "5 bytes");
        assert_eq!(preview, "\u{201c}hello\u{201d}");
        assert_eq!(osc52_preview("x").0, "1 byte");
        // A multi-line payload is clipped to its first line with a trailing ellipsis, and
        // control characters within that line are neutralized (never rendered raw).
        let (_, multi) = osc52_preview("line1\tmore\nline2");
        assert!(multi.contains("line1 more")); // tab → space
        assert!(!multi.contains('\t'));
        assert!(multi.ends_with("…\u{201d}"));
        // A long single line is clipped to 60 chars.
        let (_, long) = osc52_preview(&"a".repeat(80));
        assert_eq!(long.chars().filter(|&c| c == 'a').count(), 60);
        assert!(long.ends_with("…\u{201d}"));
    }

    #[test]
    fn paste_confirm_gates_only_risky_multiline() {
        // Bracketed-paste-aware app: never confirm (the app won't auto-run the lines).
        assert!(!paste_needs_confirm("a\nb\nc", true));
        // Non-bracketed, genuinely multi-line (interior newline) → confirm.
        assert!(paste_needs_confirm("git add .\ngit commit", false));
        assert!(paste_needs_confirm("a\nb\n", false)); // trailing newline ignored, still 2 lines
        // Non-bracketed but a single line — with or without a trailing newline → no confirm.
        assert!(!paste_needs_confirm("just one command", false));
        assert!(!paste_needs_confirm("one\n", false));
        assert!(!paste_needs_confirm("", false));
    }

    #[test]
    fn paste_preview_counts_lines_and_clips() {
        // Two lines shown verbatim; count excludes the trailing blank line.
        let (n, p) = paste_preview("ls -la\ncd /tmp\n");
        assert_eq!(n, 2);
        assert_eq!(p, "ls -la\ncd /tmp");
        // Beyond two lines: a "+N more" tail (pluralized), control chars neutralized.
        let (n, p) = paste_preview("a\tx\nb\nc\nd");
        assert_eq!(n, 4);
        assert!(p.starts_with("a x\nb")); // tab → space, first two lines
        assert!(p.contains("+2 more lines"));
        assert_eq!(paste_preview("one\ntwo\nthree").1, "one\ntwo\n… (+1 more line)");
    }

    #[test]
    fn clip_read_toast_separates_the_three_silent_cases() {
        // Text pastes — no message at all; that is the unchanged success path.
        assert!(clip_read_toast(&ClipRead::Text("hi".into())).is_none());
        // An empty clipboard is the user's own doing: a quiet note, not an error.
        let (level, msg) = clip_read_toast(&ClipRead::Empty).expect("empty deserves a note");
        assert_eq!(level, ToastLevel::Note);
        assert_eq!(msg, "Clipboard is empty");
        // No backend at all (the PR #158 Wayland shape) → visible error.
        let (level, msg) = clip_read_toast(&ClipRead::Unavailable).expect("unavailable deserves an error");
        assert_eq!(level, ToastLevel::Error);
        assert!(msg.contains("unavailable"), "got {msg:?}");
        // A backend error carries its own message, on one line.
        let (level, msg) = clip_read_toast(&ClipRead::Failed("X11 not available\nbacktrace…".into()))
            .expect("a read error deserves an error");
        assert_eq!(level, ToastLevel::Error);
        assert_eq!(msg, "Clipboard read failed: X11 not available");
    }

    #[test]
    fn first_line_trims_and_caps() {
        assert_eq!(first_line("  one  \ntwo"), "one");
        assert_eq!(first_line(""), "");
        let long = first_line(&"z".repeat(200));
        assert_eq!(long.chars().count(), 80); // 79 + the ellipsis
        assert!(long.ends_with('…'));
    }

    #[test]
    fn toast_dwell_is_longer_for_errors() {
        assert_eq!(ToastLevel::Note.dwell(), TOAST_NOTE);
        assert_eq!(ToastLevel::Error.dwell(), TOAST_ERROR);
        assert!(ToastLevel::Error.dwell() > ToastLevel::Note.dwell());
    }

    #[test]
    fn toast_expires_at_its_deadline() {
        let now = std::time::Instant::now();
        let t = Toast { text: "x".into(), level: ToastLevel::Note, until: now + TOAST_NOTE };
        assert!(t.visible_at(now));
        assert!(t.visible_at(now + TOAST_NOTE - std::time::Duration::from_millis(1)));
        // The deadline itself is already gone — the frame at `until` draws nothing.
        assert!(!t.visible_at(now + TOAST_NOTE));
        assert!(!t.visible_at(now + TOAST_NOTE + std::time::Duration::from_secs(1)));
    }

    #[test]
    fn toast_rect_sits_bottom_right_inside_the_band() {
        // 10 cells × 8px + 20px padding = 100 wide; 16 + 8 = 24 tall.
        let [x, y, w, h] = toast_rect(10, 8.0, 16.0, 800.0, 40.0, 600.0);
        assert_eq!([w, h], [100.0, 24.0]);
        assert_eq!(x, 800.0 - 100.0 - 12.0); // right-aligned with a 12px margin
        assert_eq!(y, 600.0 - 24.0 - 12.0); // sits above the bottom of the grid band
        // A long message is capped to the window rather than overflowing it.
        let [x, _, w, _] = toast_rect(400, 8.0, 16.0, 800.0, 40.0, 600.0);
        assert_eq!(w, 776.0);
        assert_eq!(x, 12.0);
        // A band too short to hold the box clamps to its top instead of going negative.
        let [_, y, _, _] = toast_rect(10, 8.0, 16.0, 800.0, 40.0, 50.0);
        assert_eq!(y, 42.0);
    }

    #[test]
    fn squarify_areas_are_proportional() {
        // Areas ∝ weights, boxes stay inside the rect and roughly tile it.
        let rect = [0.0, 0.0, 400.0, 300.0];
        let w = [60u64, 30, 10];
        let boxes = squarify(&w, rect);
        assert_eq!(boxes.len(), 3);
        let total_area: f32 = boxes.iter().map(|b| b[2] * b[3]).sum();
        assert!((total_area - 400.0 * 300.0).abs() < 1.0, "boxes should tile the rect");
        let a: Vec<f32> = boxes.iter().map(|b| b[2] * b[3]).collect();
        // 60:30:10 → the first box ~6× the third, second ~3×.
        assert!((a[0] / a[2] - 6.0).abs() < 0.1);
        assert!((a[1] / a[2] - 3.0).abs() < 0.1);
        for b in &boxes {
            assert!(b[0] >= -0.01 && b[1] >= -0.01);
            assert!(b[0] + b[2] <= 400.01 && b[1] + b[3] <= 300.01);
        }
        // Empty / zero-weight inputs don't panic.
        assert!(squarify(&[], rect).is_empty());
        assert_eq!(squarify(&[0, 0], rect).len(), 2);
    }

    /// A `DuNode` literal, for the sunburst layout tests.
    fn du(name: &str, size_kb: u64, children: Vec<DuNode>) -> DuNode {
        DuNode { name: name.to_string(), path: format!("/r/{name}"), size_kb, children }
    }

    #[test]
    fn sunburst_angles_are_proportional() {
        use std::f32::consts::TAU;
        // 60 + 30 under a 100 root, so 10 is the root's own `(files here)` remainder.
        let tree = du("root", 100, vec![du("a", 60, vec![du("a1", 60, vec![])]), du("b", 30, vec![])]);
        let arcs = sunburst(&tree, [200.0, 200.0], 40.0, 30.0, DU_RING_DEPTH);
        // a (depth 0), a1 (depth 1, nested in a), b (depth 0), the remainder (depth 0).
        assert_eq!(arcs.len(), 4);
        let span = |i: usize| arcs[i].a1 - arcs[i].a0;
        assert!((span(0) - TAU * 0.6).abs() < 1e-4, "a should take 60% of the turn");
        assert!((span(2) - TAU * 0.3).abs() < 1e-4, "b should take 30%");
        assert!((span(3) - TAU * 0.1).abs() < 1e-4, "the remainder closes the ring");
        // Sectors tile their parent's sweep: b starts where a ends, and the ring closes.
        assert!((arcs[0].a0 - 0.0).abs() < 1e-4, "the first sector starts at 12 o'clock");
        assert!((arcs[2].a0 - arcs[0].a1).abs() < 1e-4);
        assert!((arcs[3].a1 - TAU).abs() < 1e-3, "the sectors sum to a full turn");
        // Depth sets the radius band; a child is nested inside its parent's sweep.
        assert_eq!([arcs[0].r0, arcs[0].r1], [40.0, 70.0]);
        assert_eq!([arcs[1].r0, arcs[1].r1], [70.0, 100.0]);
        assert!(arcs[1].a0 >= arcs[0].a0 - 1e-4 && arcs[1].a1 <= arcs[0].a1 + 1e-4);
        // The remainder is not zoomable and takes the renderer's muted fill, not a palette one.
        assert!(arcs[3].zoom.is_none() && arcs[3].color.is_none());
        assert_eq!(arcs[3].name, "(files here)");
        // Real directories carry the index path from the view node, deepest-last.
        assert_eq!(arcs[0].zoom.as_deref(), Some(&[0usize][..]));
        assert_eq!(arcs[1].zoom.as_deref(), Some(&[0usize, 0][..]));
        assert_eq!(arcs[2].zoom.as_deref(), Some(&[1usize][..]));
    }

    #[test]
    fn sunburst_drops_slivers_and_bounds_depth() {
        // A child too thin to see takes its subtree with it rather than emitting geometry.
        let tiny = du("root", 1_000_000, vec![du("big", 999_999, vec![]), du("sliver", 1, vec![du("x", 1, vec![])])]);
        let arcs = sunburst(&tiny, [100.0, 100.0], 20.0, 20.0, DU_RING_DEPTH);
        assert!(arcs.iter().all(|a| a.name != "sliver" && a.name != "x"));
        assert!(arcs.iter().any(|a| a.name == "big"));

        // Nesting stops at DU_RING_DEPTH bands however deep the tree runs.
        let mut node = du("leaf", 100, vec![]);
        for i in 0..8 {
            node = du(&format!("d{i}"), 100, vec![node]);
        }
        let arcs = sunburst(&node, [100.0, 100.0], 20.0, 10.0, DU_RING_DEPTH);
        let outer = arcs.iter().fold(0.0_f32, |m, a| m.max(a.r1));
        assert_eq!(outer, 20.0 + DU_RING_DEPTH as f32 * 10.0);
        assert!(arcs.iter().all(|a| a.r0 >= 20.0));

        // Degenerate inputs don't panic or emit anything.
        assert!(sunburst(&du("empty", 0, vec![]), [0.0, 0.0], 10.0, 10.0, 4).is_empty());
        assert!(sunburst(&du("leaf", 10, vec![]), [0.0, 0.0], 10.0, 10.0, 4).is_empty());

        // The band count follows the view's own depth, which is what keeps the rings
        // filling the circle after a zoom to the bottom of the scan.
        let flat = du("root", 10, vec![du("only", 10, vec![])]);
        assert_eq!(subtree_depth(&flat, DU_RING_DEPTH), 1);
        assert_eq!(subtree_depth(&du("leaf", 1, vec![]), DU_RING_DEPTH), 0);
        assert_eq!(subtree_depth(&tiny, DU_RING_DEPTH), 2);
    }

    /// `du -k -x --max-depth=4` on a small tree, in the post-order `du` actually prints:
    /// every child before its parent, the root last.
    const DU_STREAM: &str = "\
10\t/r/a/x/deep
40\t/r/a/x
50\t/r/a
20\t/r/b
100\t/r
";

    #[test]
    fn a_finished_stream_agrees_with_the_batch_parser() {
        // The streaming builder is a second implementation of something that already
        // works, so the bar is that it agrees with it exactly once the rows are all in —
        // names, paths, sizes, child order, every level.
        let mut b = DuBuild::new("/r");
        for line in DU_STREAM.lines() {
            assert!(b.push_line(line), "rejected a well-formed row: {line}");
        }
        let streamed = b.tree().expect("a tree");
        let batched = sampa_dumap::parse_du(DU_STREAM).expect("a tree");
        assert_eq!(streamed, batched);
        assert_eq!(b.dirs(), 5);
    }

    #[test]
    fn a_partial_stream_is_rooted_where_the_scan_started() {
        // This is the whole reason the builder exists. Mid-scan, `du` has printed only
        // deep directories, and parse_du — which infers the root from the rows — roots the
        // tree four levels down, where it reshuffles as more arrives.
        let half = "10\t/r/a/x/deep\n40\t/r/a/x\n";
        assert_eq!(sampa_dumap::parse_du(half).unwrap().path, "/r/a/x");

        let mut b = DuBuild::new("/r");
        for line in half.lines() {
            b.push_line(line);
        }
        let t = b.tree().expect("a tree");
        assert_eq!(t.path, "/r", "the view must stay rooted at the scanned directory");
        // `a` has no row of its own yet, so it is sized by the one child that has arrived —
        // a lower bound, and the chain to it is linked even though nothing printed it.
        assert_eq!(t.size_kb, 40);
        assert_eq!(t.children.len(), 1);
        let a = &t.children[0];
        assert_eq!((a.name.as_str(), a.size_kb), ("a", 40));
        assert_eq!((a.children[0].name.as_str(), a.children[0].size_kb), ("x", 40));
    }

    #[test]
    fn sizes_only_rise_as_rows_arrive() {
        // Every prefix of the stream must be a sane tree, and the root's size must never
        // fall — the view is read while it fills, so a size that jumped around would be
        // worse than no number at all.
        let mut b = DuBuild::new("/r");
        let mut last = 0;
        for line in DU_STREAM.lines() {
            b.push_line(line);
            if let Some(t) = b.tree() {
                assert_eq!(t.path, "/r");
                assert!(t.size_kb >= last, "root fell from {last} to {}", t.size_kb);
                last = t.size_kb;
                // A parent is never smaller than the children already under it.
                fn check(n: &DuNode) {
                    let sum: u64 = n.children.iter().map(|c| c.size_kb).sum();
                    assert!(n.size_kb >= sum, "{} is {} but holds {sum}", n.path, n.size_kb);
                    n.children.iter().for_each(check);
                }
                check(&t);
            }
        }
        assert_eq!(last, 100);
    }

    #[test]
    fn the_builder_refuses_malformed_rows_and_strays() {
        let mut b = DuBuild::new("/r");
        assert!(!b.push_line("no tab here"));
        assert!(!b.push_line("notanumber\t/r/a"));
        assert!(b.push_line(""), "blank lines are not an error");
        assert!(b.tree().is_none(), "nothing valid has arrived");

        // A path outside the scanned root is recorded but never linked into the tree, so
        // it cannot walk the parent chain past the root.
        assert!(b.push_line("5\t/elsewhere/x"));
        assert!(b.push_line("7\t/r/a"));
        let t = b.tree().unwrap();
        assert_eq!(t.children.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["a"]);
        assert_eq!(t.size_kb, 7);
    }

    #[test]
    fn the_marker_survives_a_mid_scan_relayout() {
        // The defect: `du_focus`/`du_hover` are indices into `du_arcs`, and the
        // progressive scan rebuilds that list four times a second. A directory finishing
        // its walk grows and overtakes its siblings, every later sector shifts along, and
        // the index that named one directory silently names another. Observed live on
        // 0.17.0: a marker left on `.config` read `Documents` nine seconds later with no
        // key pressed, and `Enter` would have composed a `cd` to the wrong one.
        let center = [200.0, 200.0];
        // Mid-scan: `.config` has been fully walked, `Documents` has barely started.
        // Root totals exceed the children deliberately, so each layout also carries a
        // `(files here)` remainder to mark.
        let during = du(
            "root",
            120,
            vec![
                du(".config", 60, vec![du("gtk", 40, vec![])]),
                du("Documents", 30, vec![du("GitHub", 30, vec![])]),
                du(".cache", 10, vec![du("pip", 10, vec![])]),
            ],
        );
        let before = sunburst(&during, center, 40.0, 60.0, 2);
        let at = before.iter().position(|a| a.name == ".config").unwrap();
        let id = arc_mark_id(&before, Some(at));
        assert_eq!(id, Some(("/r/.config".to_string(), false)));

        // A few hundred milliseconds later `Documents` has overtaken it.
        let after_tree = du(
            "root",
            180,
            vec![
                du("Documents", 80, vec![du("GitHub", 80, vec![])]),
                du(".config", 60, vec![du("gtk", 40, vec![])]),
                du(".cache", 10, vec![du("pip", 10, vec![])]),
            ],
        );
        let after = sunburst(&after_tree, center, 40.0, 60.0, 2);

        // The index alone is still perfectly in range — and now means something else.
        // That is why "clear it when out of range" never caught this.
        assert!(at < after.len());
        assert_ne!(after[at].name, ".config", "the drift this guards against");

        // Re-pointed by identity, the marker is still on `.config`.
        let moved = arc_mark_find(&after, id.clone()).expect("still on screen");
        assert_eq!(after[moved].name, ".config");
        assert_ne!(moved, at, "it genuinely had to move");

        // `(files here)` carries its *parent's* path, so a path alone is ambiguous: with
        // `.config` keeping bytes of its own, two sectors in this layout have the path
        // `/r/.config` — the directory, and the remainder inside it. Identity has to say
        // which, or marking one can re-point onto the other.
        let twins: Vec<usize> =
            (0..after.len()).filter(|&i| after[i].path == "/r/.config").collect();
        assert_eq!(twins.len(), 2, "expected the directory and its own remainder");
        assert_eq!(arc_mark_find(&after, id).map(|i| after[i].zoom.is_some()), Some(true));
        let rem = before
            .iter()
            .position(|a| a.zoom.is_none() && a.path == "/r/.config")
            .unwrap();
        let rem_id = arc_mark_id(&before, Some(rem));
        assert_eq!(rem_id, Some(("/r/.config".to_string(), true)));
        let rem_moved = arc_mark_find(&after, rem_id).expect("still on screen");
        assert!(after[rem_moved].zoom.is_none(), "the remainder re-pointed onto its parent");
        assert_ne!(rem_moved, moved, "the two sectors must not collapse into one mark");

        // A sector that is gone drops the marker rather than landing on a stranger.
        assert_eq!(arc_mark_find(&after, Some(("/r/nowhere".into(), false))), None);
        assert_eq!(arc_mark_find(&after, None), None);
    }

    /// A treemap cell, for the keyboard-navigation tests. `child` is `Some` for a real
    /// directory and `None` for the `(files here)` remainder, exactly as `du_relayout`
    /// builds them.
    fn bx(name: &str, rect: [f32; 4]) -> DuBox {
        DuBox {
            rect,
            name: name.to_string(),
            path: format!("/r/{name}"),
            size_kb: 1,
            child: Some(0),
        }
    }

    fn bx_name(boxes: &[DuBox], at: Option<usize>) -> Option<&str> {
        at.map(|i| boxes[i].name.as_str())
    }

    #[test]
    fn arrow_steps_walk_the_treemap() {
        // A plain 2x2 tiling of a 100x100 area — the four directions should mean the four
        // directions, with the edges as end-stops.
        let boxes = vec![
            bx("a", [0.0, 0.0, 50.0, 50.0]),
            bx("b", [50.0, 0.0, 50.0, 50.0]),
            bx("c", [0.0, 50.0, 50.0, 50.0]),
            bx("d", [50.0, 50.0, 50.0, 50.0]),
        ];
        let at = |n: &str| boxes.iter().position(|b| b.name == n);
        let step = |from: &str, dir| bx_name(&boxes, rect_step(&boxes, at(from), dir));

        assert_eq!(step("a", DuDir::Right), Some("b"));
        assert_eq!(step("a", DuDir::Down), Some("c"));
        assert_eq!(step("c", DuDir::Right), Some("d"));
        assert_eq!(step("d", DuDir::Up), Some("b"));
        assert_eq!(step("b", DuDir::Left), Some("a"));
        assert_eq!(step("d", DuDir::Left), Some("c"));

        // No wrapping: a rectangle has no seam to cross, unlike a ring.
        assert_eq!(step("b", DuDir::Right), None);
        assert_eq!(step("a", DuDir::Up), None);
        assert_eq!(step("a", DuDir::Left), None);
        assert_eq!(step("d", DuDir::Down), None);

        // Nothing focused yet: the first drawable cell, which is the largest.
        assert_eq!(bx_name(&boxes, rect_step(&boxes, None, DuDir::Right)), Some("a"));
        assert_eq!(rect_step(&[], None, DuDir::Right), None);

        // Full-width rows stacked on each other: the cell below shares this one's
        // horizontal centre exactly, and must not count as being to the side of it — a
        // sideways key here has nowhere to go, and turning it into a downward step would
        // make the four keys mean three directions.
        let rows = vec![
            bx("upper", [0.0, 0.0, 100.0, 20.0]),
            bx("lower", [0.0, 20.0, 100.0, 20.0]),
        ];
        assert_eq!(rect_step(&rows, Some(0), DuDir::Right), None);
        assert_eq!(rect_step(&rows, Some(0), DuDir::Left), None);
        assert_eq!(bx_name(&rows, rect_step(&rows, Some(0), DuDir::Down)), Some("lower"));
    }

    #[test]
    fn a_sideways_step_stays_in_the_row_it_started_in() {
        // A squarified treemap is a tiling, not a grid, so a cell in the row above can
        // have a *nearer* centre than the cell actually beside you. Ranking by distance
        // alone steps out of the row, which reads as the key having gone astray.
        //
        //   0        25   35                             100
        //   +-------------+-------------------------------+   y 0..20
        //   |     top     |                               |
        //   +--+----------+-------------------------------+
        //   |  |                                          |
        //   |a |              beside                       |  y 40..60
        //
        let boxes = vec![
            bx("a", [0.0, 40.0, 20.0, 20.0]),      // centre (10, 50)
            bx("beside", [20.0, 40.0, 60.0, 20.0]), // centre (50, 50): 40px away, same row
            bx("top", [25.0, 0.0, 10.0, 20.0]),     // centre (30, 10): 20px away, row above
        ];
        let a = Some(0);
        assert_eq!(
            bx_name(&boxes, rect_step(&boxes, a, DuDir::Right)),
            Some("beside"),
            "the nearer centre belongs to a cell that does not touch this row"
        );
        // Overlap is a preference, not a requirement: nothing sits directly over `a`, and
        // the nearest cell above it is still better than refusing the key and stranding
        // the marker in the corner.
        assert_eq!(bx_name(&boxes, rect_step(&boxes, a, DuDir::Up)), Some("top"));
        // Where a cell *does* sit directly over, that is the one the key reaches.
        assert_eq!(
            bx_name(&boxes, rect_step(&boxes, Some(1), DuDir::Up)),
            Some("top"),
            "`top` overlaps `beside` horizontally"
        );
    }

    #[test]
    fn a_cell_too_thin_to_draw_is_not_a_destination() {
        // The renderer skips cells under 1.5px on either side; stepping onto one would
        // move the marker somewhere the user cannot see it, and read out a path with no
        // cell beside it.
        let boxes = vec![
            bx("a", [0.0, 0.0, 50.0, 50.0]),
            bx("sliver", [50.0, 0.0, 0.4, 50.0]),
            bx("b", [51.0, 0.0, 49.0, 50.0]),
        ];
        assert_eq!(bx_name(&boxes, rect_step(&boxes, Some(0), DuDir::Right)), Some("b"));
        assert_eq!(bx_name(&boxes, rect_step(&boxes, Some(2), DuDir::Left)), Some("a"));
        // Including as the opening position, where the largest cell may itself be a sliver
        // in a window too small to lay the view out in.
        let thin_first = vec![bx("sliver", [0.0, 0.0, 0.4, 50.0]), bx("a", [1.0, 0.0, 49.0, 50.0])];
        assert_eq!(bx_name(&thin_first, rect_step(&thin_first, None, DuDir::Right)), Some("a"));
    }

    #[test]
    fn stepping_right_across_a_real_squarified_row_never_skips_a_cell() {
        // The hand-built tilings above are tidy; this one is whatever the real layout
        // produces for a plausible set of sizes. The assertion is a property rather than a
        // name, because the point is that it holds for a tiling nobody chose.
        let weights: Vec<u64> = vec![900, 540, 300, 180, 120, 90, 60, 40, 25, 10];
        let rects = squarify(&weights, [0.0, 0.0, 640.0, 400.0]);
        let boxes: Vec<DuBox> = rects
            .iter()
            .enumerate()
            .map(|(i, r)| bx(&format!("c{i}"), *r))
            .collect();

        let mut seen = vec![0usize];
        let mut at = 0usize;
        while let Some(next) = rect_step(&boxes, Some(at), DuDir::Right) {
            let (cur, to) = (&boxes[at], &boxes[next]);
            assert!(
                to.rect[0] + 0.5 * to.rect[2] > cur.rect[0] + 0.5 * cur.rect[2],
                "a rightward step must move right: {} -> {}",
                cur.name,
                to.name
            );
            assert!(
                to.rect[1] < cur.rect[1] + cur.rect[3] && cur.rect[1] < to.rect[1] + to.rect[3],
                "{} and {} do not share any row",
                cur.name,
                to.name
            );
            // Nothing drawable lies between them in the same row — the step is to the
            // neighbour, not over its head.
            for b in &boxes {
                let between = b.rect[0] + 0.5 * b.rect[2] > cur.rect[0] + 0.5 * cur.rect[2]
                    && b.rect[0] + 0.5 * b.rect[2] < to.rect[0] + 0.5 * to.rect[2];
                let shares_row =
                    b.rect[1] < cur.rect[1] + cur.rect[3] && cur.rect[1] < b.rect[1] + b.rect[3];
                let drawable = b.rect[2] >= 1.5 && b.rect[3] >= 1.5;
                assert!(
                    !(between && shares_row && drawable),
                    "{} was skipped stepping {} -> {}",
                    b.name,
                    cur.name,
                    to.name
                );
            }
            assert!(!seen.contains(&next), "a rightward walk must not revisit a cell");
            seen.push(next);
            at = next;
        }
        assert!(seen.len() > 1, "the layout gave nothing to walk across");
    }

    #[test]
    fn the_treemap_marker_survives_a_relayout() {
        // The same hazard as the rings (see `the_marker_survives_a_mid_scan_relayout`):
        // the boxes are rebuilt four times a second while the scan runs, and a directory
        // overtaking its siblings shifts every later cell along. Within one level a name
        // is unique, so the name is the identity — but the `(files here)` remainder
        // carries the *view's* path, so a path would not be.
        let during = vec![bx(".config", [0.0, 0.0, 60.0, 50.0]), bx(".cache", [60.0, 0.0, 40.0, 50.0])];
        let at = during.iter().position(|b| b.name == ".config").unwrap();
        let id = box_mark_id(&during, Some(at));
        assert_eq!(id, Some((".config".to_string(), false)));

        // `Documents` finishes its walk and takes first place; `.config` slides along.
        let after = vec![
            bx("Documents", [0.0, 0.0, 50.0, 50.0]),
            bx(".config", [50.0, 0.0, 30.0, 50.0]),
            bx(".cache", [80.0, 0.0, 20.0, 50.0]),
        ];
        assert!(at < after.len(), "the stale index is still in range — that is the trap");
        assert_ne!(after[at].name, ".config", "the drift this guards against");

        let moved = box_mark_find(&after, id).expect("still on screen");
        assert_eq!(after[moved].name, ".config");
        assert_ne!(moved, at, "it genuinely had to move");

        // A real directory may be named `(files here)`; the flag is what tells it from the
        // remainder cell, so marking one never re-points onto the other.
        let mut twins = vec![bx("(files here)", [0.0, 0.0, 50.0, 50.0])];
        twins.push(DuBox { child: None, ..bx("(files here)", [50.0, 0.0, 50.0, 50.0]) });
        assert_eq!(box_mark_find(&twins, box_mark_id(&twins, Some(0))), Some(0));
        assert_eq!(box_mark_find(&twins, box_mark_id(&twins, Some(1))), Some(1));

        // A cell that is gone drops the marker rather than landing on a stranger.
        assert_eq!(box_mark_find(&after, Some(("nowhere".into(), false))), None);
        assert_eq!(box_mark_find(&after, None), None);
    }

    #[test]
    fn arrow_steps_walk_the_rings() {
        // Two levels: three children of the view, each with children of its own, so there
        // are two rings to step between.
        let tree = du(
            "root",
            100,
            vec![
                du("a", 50, vec![du("a1", 30, vec![]), du("a2", 20, vec![])]),
                du("b", 30, vec![du("b1", 30, vec![])]),
                du("c", 20, vec![du("c1", 20, vec![])]),
            ],
        );
        let arcs = sunburst(&tree, [200.0, 200.0], 40.0, 60.0, 2);
        let name = |i: usize| arcs[i].name.clone();
        let inner: Vec<usize> = (0..arcs.len()).filter(|&i| arcs[i].r0 == 40.0).collect();
        assert_eq!(inner.iter().map(|&i| name(i)).collect::<Vec<_>>(), vec!["a", "b", "c"]);

        // Nothing focused: the first step lands on the largest sector of the inner ring.
        let start = arc_step(&arcs, None, DuStep::Next).unwrap();
        assert_eq!(name(start), "a");

        // Along the ring, clockwise, wrapping at 12 o'clock rather than stopping there —
        // a ring is a circle, and an end-stop would strand the sectors either side of the
        // seam.
        let b = arc_step(&arcs, Some(start), DuStep::Next).unwrap();
        let c = arc_step(&arcs, Some(b), DuStep::Next).unwrap();
        assert_eq!((name(b).as_str(), name(c).as_str()), ("b", "c"));
        assert_eq!(name(arc_step(&arcs, Some(c), DuStep::Next).unwrap()), "a");
        assert_eq!(name(arc_step(&arcs, Some(start), DuStep::Prev).unwrap()), "c");

        // Outward follows the focused sector's own angle, so it lands inside it — `a`'s
        // first child, not `b`'s.
        let a1 = arc_step(&arcs, Some(start), DuStep::Out).unwrap();
        assert_eq!(name(a1), "a1");
        // Containment is checked through the zoom index path, which is the structural
        // link the view navigates by. (Not the `path` string: this module's test helper
        // gives every node a flat `/r/<name>`, so a prefix test there would pass on the
        // names happening to share letters and prove nothing.)
        let (parent, child) = (arcs[start].zoom.clone().unwrap(), arcs[a1].zoom.clone().unwrap());
        assert_eq!(child[..parent.len()], parent[..], "{child:?} is not under {parent:?}");
        assert_eq!(child.len(), parent.len() + 1);
        // And back in again returns to the parent, not to wherever the ring starts.
        assert_eq!(name(arc_step(&arcs, Some(a1), DuStep::In).unwrap()), "a");

        // The two end-stops, which the caller tells apart: nothing outside the last ring,
        // and nothing inside the first (the hub is not a sector).
        assert_eq!(arc_step(&arcs, Some(a1), DuStep::Out), None);
        assert_eq!(arc_step(&arcs, Some(start), DuStep::In), None);
        assert_eq!(arc_step(&[], None, DuStep::Next), None);
    }

    #[test]
    fn stepping_out_stays_inside_the_sector_it_came_from() {
        // The property behind `Out`: whichever sector is focused, the one it steps to must
        // be a child of it. A mid-angle that fell outside would hand the user a sector
        // from a neighbouring branch, which looks like navigation and isn't.
        let kids: Vec<_> = (0..7)
            .map(|i| {
                let gk = (0..3).map(|j| du(&format!("g{i}{j}"), 10 + j, vec![])).collect();
                du(&format!("k{i}"), 40 + i, gk)
            })
            .collect();
        let tree = du("root", 500, kids);
        let arcs = sunburst(&tree, [300.0, 300.0], 50.0, 70.0, 2);
        let mut checked = 0;
        let mut remainders = 0;
        for (i, a) in arcs.iter().enumerate() {
            if a.r0 != 50.0 {
                continue;
            }
            // `(files here)` is a sector like any other to the stepper, and it is reachable
            // along the ring — but it is the bytes sitting in this directory, not a
            // directory, so there is nothing to step out into. 500 against 301 of children
            // puts a large one on the inner ring here, which is why this is checked.
            if a.zoom.is_none() {
                assert_eq!(arc_step(&arcs, Some(i), DuStep::Out), None, "the remainder has no children");
                remainders += 1;
                continue;
            }
            let out = arc_step(&arcs, Some(i), DuStep::Out).expect("every directory here has children");
            let (parent, child) = (a.zoom.clone().unwrap(), arcs[out].zoom.clone().unwrap());
            assert_eq!(
                child[..parent.len()],
                parent[..],
                "stepping out of {} reached {}",
                a.name,
                arcs[out].name
            );
            assert_eq!(child.len(), parent.len() + 1);
            assert_eq!(arc_step(&arcs, Some(out), DuStep::In), Some(i), "in is not the inverse of out");
            checked += 1;
        }
        assert_eq!((checked, remainders), (7, 1));
    }

    #[test]
    fn arc_label_room_never_shrinks_as_a_sector_widens() {
        // The defect this guards: a sector sweeping the whole dial reported zero room and
        // was dropped by the label gate, so the single biggest directory in a zoomed view
        // went unlabelled while its smaller children were labelled.
        let whole = du("root", 100, vec![du("only", 100, vec![])]);
        let arcs = sunburst(&whole, [200.0, 200.0], 40.0, 60.0, 1);
        assert_eq!(arcs.len(), 1);
        assert!(
            (arcs[0].a1 - arcs[0].a0 - std::f32::consts::TAU).abs() < 1e-3,
            "expected a full turn, got {}",
            arcs[0].a1 - arcs[0].a0
        );
        let (_, room, _) = arc_label_box(&arcs[0]);
        assert!(room > 46.0, "a full-turn sector must clear the label gate, got {room}");
        // At or past a half turn the room holds at the diameter at that radius.
        assert!((room - 2.0 * 0.5 * (40.0 + 100.0)).abs() < 1e-3, "got {room}");

        // The property the unclamped chord broke: within one band, a wider sector is never
        // given less room than a narrower one. Sweeps either side of the half turn.
        let mut widest = 0.0_f32;
        for parts in [16_u64, 8, 5, 4, 3, 2, 1] {
            let kids: Vec<_> = (0..parts).map(|i| du(&format!("k{i}"), 100, vec![])).collect();
            let arcs = sunburst(&du("root", 100 * parts, kids), [200.0, 200.0], 40.0, 60.0, 1);
            let (_, room, _) = arc_label_box(&arcs[0]);
            assert!(
                room >= widest,
                "{parts} equal parts: room {room} is less than the {widest} of a narrower sector"
            );
            widest = room;
        }
    }

    #[test]
    fn arc_hit_agrees_with_the_layout() {
        let tree = du("root", 100, vec![du("a", 50, vec![]), du("b", 50, vec![])]);
        let arcs = sunburst(&tree, [200.0, 200.0], 40.0, 60.0, DU_RING_DEPTH);
        assert_eq!(arcs.len(), 2);
        // Each sector's own centroid hits it, and only it.
        for (i, a) in arcs.iter().enumerate() {
            let (pos, _, _) = arc_label_box(a);
            assert!(arc_hit(a, pos[0], pos[1]), "sector {i} should contain its centroid");
            for (j, other) in arcs.iter().enumerate() {
                if i != j {
                    assert!(!arc_hit(other, pos[0], pos[1]), "sector {j} should not claim {i}'s centroid");
                }
            }
        }
        // An equal split puts `a` on the right of the dial and `b` on the left (clockwise
        // from 12 o'clock), which is what the angle convention promises.
        assert!(arc_hit(&arcs[0], 280.0, 200.0) && !arc_hit(&arcs[1], 280.0, 200.0));
        assert!(arc_hit(&arcs[1], 120.0, 200.0) && !arc_hit(&arcs[0], 120.0, 200.0));
        // The hub and the space beyond the outer ring belong to no sector.
        assert!(arcs.iter().all(|a| !arc_hit(a, 200.0, 200.0)));
        assert!(arcs.iter().all(|a| !arc_hit(a, 200.0, 20.0)));
    }

    #[test]
    fn arc_bbox_covers_its_sector() {
        let tree = du("root", 100, vec![du("a", 55, vec![]), du("b", 25, vec![]), du("c", 20, vec![])]);
        let arcs = sunburst(&tree, [150.0, 150.0], 30.0, 50.0, DU_RING_DEPTH);
        for a in &arcs {
            let [bx, by, bw, bh] = arc_bbox(a);
            // Sample the sector densely: every point inside it must be inside the quad, or
            // the fragment shader would never be asked to shade it.
            for k in 0..=20 {
                let t = k as f32 / 20.0;
                let ang = a.a0 + t * (a.a1 - a.a0);
                for &r in &[a.r0, 0.5 * (a.r0 + a.r1), a.r1] {
                    let (x, y) = (a.center[0] + r * ang.sin(), a.center[1] - r * ang.cos());
                    assert!(
                        x >= bx && x <= bx + bw && y >= by && y <= by + bh,
                        "({x}, {y}) at r={r} escapes the bbox [{bx}, {by}, {bw}, {bh}]"
                    );
                }
            }
        }
    }

    #[test]
    fn shell_quote_only_when_needed() {
        // Safe paths pass through; anything with whitespace/specials gets single-quoted.
        assert_eq!(shell_quote("src/app"), "src/app");
        assert_eq!(shell_quote("a.b-c_1"), "a.b-c_1");
        assert_eq!(shell_quote("my docs"), "'my docs'");
        assert_eq!(shell_quote("weird$name"), "'weird$name'");
        // Embedded single quote is escaped as '\'' and the empty string quotes to ''.
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn field_spans_locates_columns() {
        // Char-index spans map to grid cells for in-place recolouring.
        let line = "mpb  146585  18.3  0.6  3905396  189640 ?  RNl  20:31  0:07 ./sampa2";
        let s = field_spans(line, 6);
        assert_eq!(s.len(), 6);
        // Field 2 is %CPU, field 3 %MEM — the spans the in-place decorator heat-colours.
        assert_eq!(&line[s[2].0..s[2].1], "18.3");
        assert_eq!(&line[s[3].0..s[3].1], "0.6");
        assert_eq!(&line[s[5].0..s[5].1], "189640");
        // Fewer fields than requested → returns what it found, no panic.
        assert_eq!(field_spans("a b", 6).len(), 2);
        assert_eq!(field_spans("   ", 6).len(), 0);
    }

    #[test]
    fn fmt_etime_scales() {
        assert_eq!(fmt_etime(45), "45s");
        assert_eq!(fmt_etime(12 * 60), "12m");
        assert_eq!(fmt_etime(3 * 3600 + 7 * 60), "3h07m");
        assert_eq!(fmt_etime(2 * 86400 + 5 * 3600), "2d05h");
    }

    #[test]
    fn truncate_marks_cuts_and_leaves_fits() {
        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("exactfit!!", 10), "exactfit!!");
        assert_eq!(truncate_chars("way too long here", 8), "way too…");
        assert_eq!(truncate_chars("x", 0), "");
    }

    // --- escape hardening (§13) ---
    #[test]
    fn title_is_sanitized() {
        assert_eq!(sanitize_title("hi\x07\x1b]bye\nend"), "hi]byeend");
        assert_eq!(sanitize_title(&"x".repeat(500)).chars().count(), 256);
    }

    // Build a Term wired to an EventProxy, returning the reply (PTY) and app (UI)
    // receivers so tests can observe both channels.
    fn proxy_term(
        cols: usize,
        rows: usize,
    ) -> (
        Term<EventProxy>,
        std::sync::mpsc::Receiver<Reply>,
        std::sync::mpsc::Receiver<AppEvent>,
    ) {
        use std::sync::mpsc::channel;
        let (reply_tx, reply_rx) = channel();
        let (app_tx, app_rx) = channel();
        let term = Term::new(
            TermConfig::default(),
            &TermSize::new(cols, rows),
            EventProxy { reply_tx, app_tx },
        );
        (term, reply_rx, app_rx)
    }

    #[test]
    fn da_query_routes_a_reply() {
        let (mut term, reply_rx, _app_rx) = proxy_term(10, 2);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"\x1b[c"); // Primary Device Attributes
        let replies: Vec<Vec<u8>> =
            reply_rx.try_iter().map(|r| resolve_reply(r, &term)).collect();
        assert!(
            replies.iter().any(|b| b.starts_with(b"\x1b[?")),
            "DA query produced no device-attributes reply"
        );
    }

    #[test]
    fn osc4_color_query_reflects_set_value() {
        let (mut term, reply_rx, _app_rx) = proxy_term(4, 2);
        let mut parser: Processor = Processor::new();
        // Set palette color 1 to pure red, then query it (OSC 4 ; 1 ; ?).
        parser.advance(&mut term, b"\x1b]4;1;rgb:ff/00/00\x1b\\\x1b]4;1;?\x1b\\");
        let out: Vec<u8> = reply_rx
            .try_iter()
            .flat_map(|r| resolve_reply(r, &term))
            .collect();
        let s = String::from_utf8_lossy(&out);
        assert!(
            s.contains("rgb:ffff/0000/0000"),
            "color query should report the app-set red, got {s:?}"
        );
    }

    #[test]
    fn osc52_write_surfaces_for_gating() {
        let (mut term, _reply_rx, app_rx) = proxy_term(10, 2);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"\x1b]52;c;aGk=\x07"); // OSC 52 set clipboard to "hi"
        let events: Vec<_> = app_rx.try_iter().collect();
        assert!(
            events.iter().any(|e| matches!(e, AppEvent::ClipboardStore(_))),
            "OSC 52 write should surface as a ClipboardStore (gated in drain, default-deny)"
        );
    }

    #[test]
    fn osc52_read_never_echoes_to_pty() {
        let (mut term, reply_rx, _app_rx) = proxy_term(10, 2);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"\x1b]52;c;?\x07"); // OSC 52 *read* request
        assert!(
            reply_rx.try_iter().next().is_none(),
            "OSC 52 read must not echo clipboard contents back to the PTY"
        );
    }

    #[test]
    fn decrqcra_scanner_detects_request() {
        let mut sc = DecrqcraScanner::new();
        let reqs = sc.feed(b"\x1b[1;0;1;1;1;2*y");
        assert_eq!(reqs.len(), 1);
        let (pos, ev) = &reqs[0];
        assert_eq!(*pos, 15); // whole sequence consumed
        let ScanEvent::Decrqcra(r) = ev else { panic!("expected DECRQCRA") };
        assert_eq!(r.pid, 1);
        assert_eq!((r.top, r.left, r.bottom, r.right), (Some(1), Some(1), Some(1), Some(2)));
        // A normal CSI (cursor move) is not mistaken for either sequence.
        assert!(DecrqcraScanner::new().feed(b"\x1b[1;2H").is_empty());
    }

    #[test]
    fn dcs_scanner_and_decrqss_replies() {
        // DECRQSS `DCS $q m ST` is extracted; other DCS is ignored.
        let mut sc = DcsScanner::new();
        assert_eq!(sc.feed(b"\x1bP$qm\x1b\\"), vec![b"m".to_vec()]);
        assert!(DcsScanner::new().feed(b"\x1bPnot-decrqss\x1b\\").is_empty());

        let (mut term, _r, _a) = proxy_term(10, 2);
        let mut parser: Processor = Processor::new();
        // SGR 1 (bold), then the pen reports 0;1; DECSCL is fixed.
        parser.advance(&mut term, b"\x1b[1m");
        assert_eq!(decrqss_reply(b"m", &term), b"\x1bP1$r0;1m\x1b\\".to_vec());
        assert_eq!(decrqss_reply(b"\"p", &term), b"\x1bP1$r64;1\"p\x1b\\".to_vec());
        assert_eq!(decrqss_reply(b"+q", &term), b"\x1bP1$r0+q\x1b\\".to_vec());
        // Unsupported query → invalid.
        assert_eq!(decrqss_reply(b"zz", &term), b"\x1bP0$r\x1b\\".to_vec());
    }

    #[test]
    fn decrqm_modifiable_reports_shadow_state() {
        use std::collections::HashMap;
        let mut shadow: HashMap<(bool, u16), bool> = HashMap::new();
        // Untracked / untoggled DEC mode 5 (DECSCNM) defaults to reset (2), overriding
        // alacritty's "not recognized" (0).
        assert_eq!(decrqm_modifiable(b"\x1b[?5;0$y", &shadow), Some(b"\x1b[?5;2$y".to_vec()));
        // After DECSET(5): set (1).
        shadow.insert((true, 5), true);
        assert_eq!(decrqm_modifiable(b"\x1b[?5;0$y", &shadow), Some(b"\x1b[?5;1$y".to_vec()));
        // ANSI KAM (mode 2) tracked in the ANSI namespace.
        shadow.insert((false, 2), true);
        assert_eq!(decrqm_modifiable(b"\x1b[2;0$y", &shadow), Some(b"\x1b[2;1$y".to_vec()));
        // A mode we don't shadow is left alone.
        assert_eq!(decrqm_modifiable(b"\x1b[?1;0$y", &shadow), None);
    }

    #[test]
    fn scanner_detects_mode_set() {
        // DECSET 5 (DECSCNM) → SetMode { dec, mode: 5, set: true }.
        let ev = DecrqcraScanner::new().feed(b"\x1b[?5h");
        assert!(matches!(ev[..], [(_, ScanEvent::SetMode { dec: true, mode: 5, set: true })]));
        // ANSI RM 2 (KAM) → reset.
        let ev = DecrqcraScanner::new().feed(b"\x1b[2l");
        assert!(matches!(ev[..], [(_, ScanEvent::SetMode { dec: false, mode: 2, set: false })]));
        // A mode we don't shadow emits nothing (left to the engine).
        assert!(DecrqcraScanner::new().feed(b"\x1b[?25h").is_empty());
    }

    #[test]
    fn scanner_detects_selective_erase() {
        // DECSED: CSI ? Ps J  → SelectiveErase { line: false }.
        let ev = DecrqcraScanner::new().feed(b"\x1b[?0J");
        assert!(matches!(ev[..], [(_, ScanEvent::SelectiveErase { line: false, ps: 0 })]));
        // DECSEL: CSI ? Ps K  → SelectiveErase { line: true }.
        let ev = DecrqcraScanner::new().feed(b"\x1b[?2K");
        assert!(matches!(ev[..], [(_, ScanEvent::SelectiveErase { line: true, ps: 2 })]));
        // Default (no param): CSI ? J → ps 0.
        let ev = DecrqcraScanner::new().feed(b"\x1b[?J");
        assert!(matches!(ev[..], [(_, ScanEvent::SelectiveErase { line: false, ps: 0 })]));
        // The NON-private CSI Ps J (plain ED) is alacritty's job — not our event.
        assert!(DecrqcraScanner::new().feed(b"\x1b[0J").is_empty());
    }

    #[test]
    fn scanner_detects_decstr() {
        let ev = DecrqcraScanner::new().feed(b"\x1b[!p");
        assert_eq!(ev.len(), 1);
        assert!(matches!(ev[0].1, ScanEvent::Decstr));
        // DECRQM (`CSI $ p`) must NOT be mistaken for DECSTR.
        assert!(DecrqcraScanner::new().feed(b"\x1b[4$p").is_empty());
    }

    #[test]
    fn scanner_detects_resize() {
        let ev = DecrqcraScanner::new().feed(b"\x1b[8;25;80t");
        assert_eq!(ev.len(), 1);
        assert!(matches!(
            ev[0].1,
            ScanEvent::Resize { rows: Some(25), cols: Some(80) }
        ));
        // CSI 18 t (text-area chars) is left to the engine, not re-emitted here.
        assert!(DecrqcraScanner::new().feed(b"\x1b[18t").is_empty());
    }

    #[test]
    fn scanner_resize_distinguishes_omitted_zero_and_value() {
        let ev = |s: &[u8]| {
            let out = DecrqcraScanner::new().feed(s);
            assert_eq!(out.len(), 1, "{:?}", std::str::from_utf8(s));
            match out[0].1 {
                ScanEvent::Resize { rows, cols } => (rows, cols),
                _ => panic!("expected Resize"),
            }
        };
        // Explicit value in both dimensions.
        assert_eq!(ev(b"\x1b[8;10;90t"), (Some(10), Some(90)));
        // Omitted width (`CSI 8;H t`) keeps columns; omitted height (`CSI 8;;W t`) keeps rows.
        assert_eq!(ev(b"\x1b[8;10t"), (Some(10), None));
        assert_eq!(ev(b"\x1b[8;;90t"), (None, Some(90)));
        // Explicit 0 maximizes to the display, distinct from omitted.
        assert_eq!(ev(b"\x1b[8;0;90t"), (Some(DISPLAY_ROWS), Some(90)));
        assert_eq!(ev(b"\x1b[8;10;0t"), (Some(10), Some(DISPLAY_COLS)));
        // DECSLPP: `CSI Ps t`, Ps ≥ 24 sets the line count and keeps columns.
        assert_eq!(ev(b"\x1b[30t"), (Some(30), None));
    }

    #[test]
    fn scanner_detects_pixel_resize() {
        let out = DecrqcraScanner::new().feed(b"\x1b[4;200;360t");
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].1,
            ScanEvent::ResizePixels { h: Some(200), w: Some(360) }
        ));
    }

    #[test]
    fn scanner_detects_winop_reports() {
        for &op in &[11u16, 13, 14, 15, 16, 19] {
            let out = DecrqcraScanner::new().feed(format!("\x1b[{op}t").as_bytes());
            assert_eq!(out.len(), 1, "op {op}");
            assert!(matches!(out[0].1, ScanEvent::WinopReport(o) if o == op), "op {op}");
        }
        // The `CSI 14;2 t` (shell-window) variant still reports as op 14.
        let out = DecrqcraScanner::new().feed(b"\x1b[14;2t");
        assert!(matches!(out[0].1, ScanEvent::WinopReport(14)));
    }

    #[test]
    fn scanner_detects_osc133_markers() {
        // Both terminators: BEL and ST (ESC \).
        let bel = DecrqcraScanner::new().feed(b"\x1b]133;B\x07");
        assert!(matches!(bel.as_slice(), [(_, ScanEvent::Osc133 { kind: b'B' })]));
        let st = DecrqcraScanner::new().feed(b"\x1b]133;A\x1b\\");
        assert!(matches!(st.as_slice(), [(_, ScanEvent::Osc133 { kind: b'A' })]));
        // `C` with a trailing exit code still reports as C.
        let c = DecrqcraScanner::new().feed(b"\x1b]133;C;0\x07");
        assert!(matches!(c.as_slice(), [(_, ScanEvent::Osc133 { kind: b'C' })]));
        // Ordinary OSCs (title, clipboard) are ignored.
        assert!(DecrqcraScanner::new().feed(b"\x1b]0;my title\x07").is_empty());
        assert!(DecrqcraScanner::new().feed(b"\x1b]52;c;Zm9v\x07").is_empty());
    }

    #[test]
    fn scanner_translates_save_restore_cursor_mode() {
        // ?1048 set/reset → DECSC/DECRC translation events.
        let save = DecrqcraScanner::new().feed(b"\x1b[?1048h");
        assert_eq!(save.len(), 1);
        assert!(matches!(save[0].1, ScanEvent::SaveRestoreCursor { save: true }));
        let restore = DecrqcraScanner::new().feed(b"\x1b[?1048l");
        assert!(matches!(restore[0].1, ScanEvent::SaveRestoreCursor { save: false }));
        // Other private modes (?1049 alt-screen, ?25 cursor) are left to the engine.
        assert!(DecrqcraScanner::new().feed(b"\x1b[?1049h").is_empty());
        assert!(DecrqcraScanner::new().feed(b"\x1b[?25l").is_empty());
        // A non-private 1048 (`CSI 1048 h`) is not the private mode and is ignored.
        assert!(DecrqcraScanner::new().feed(b"\x1b[1048h").is_empty());
    }

    #[test]
    fn scanner_detects_decdsr_and_replies() {
        // `CSI ? 6 n` (DECXCPR) is detected as a private DSR carrying its Ps.
        let out = DecrqcraScanner::new().feed(b"\x1b[?6n");
        assert_eq!(out.len(), 1);
        assert!(matches!(out[0].1, ScanEvent::Decdsr { ps: 6, pid: None }));
        // `CSI ? 63 ; 123 n` (DECCKSR) carries the Pid.
        let out = DecrqcraScanner::new().feed(b"\x1b[?63;123n");
        assert!(matches!(out[0].1, ScanEvent::Decdsr { ps: 63, pid: Some(123) }));
        // A non-private DSR (`CSI 6 n`, CPR) is left to the engine.
        assert!(DecrqcraScanner::new().feed(b"\x1b[6n").is_empty());

        // Reply values: DECXCPR reports the live cursor without a page (VT level 2);
        // the rest are the fixed legal "feature absent" reports esctest accepts.
        assert_eq!(decdsr_reply(6, None, 6, 5), Some(b"\x1b[?6;5R".to_vec()));
        assert_eq!(decdsr_reply(15, None, 1, 1), Some(b"\x1b[?13n".to_vec()));
        assert_eq!(decdsr_reply(25, None, 1, 1), Some(b"\x1b[?20n".to_vec()));
        assert_eq!(decdsr_reply(26, None, 1, 1), Some(b"\x1b[?27;1n".to_vec()));
        assert_eq!(decdsr_reply(55, None, 1, 1), Some(b"\x1b[?50n".to_vec()));
        assert_eq!(decdsr_reply(56, None, 1, 1), Some(b"\x1b[?57;0n".to_vec()));
        assert_eq!(decdsr_reply(62, None, 1, 1), Some(b"\x1b[0*{".to_vec()));
        assert_eq!(decdsr_reply(63, Some(123), 1, 1), Some(b"\x1bP123!~0000\x1b\\".to_vec()));
        assert_eq!(decdsr_reply(75, None, 1, 1), Some(b"\x1b[?70n".to_vec()));
        assert_eq!(decdsr_reply(85, None, 1, 1), Some(b"\x1b[?83n".to_vec()));
        // Unknown Ps → no reply.
        assert_eq!(decdsr_reply(99, None, 1, 1), None);
    }

    #[test]
    fn decrqm_permanently_reset_modes_rewrite_zero_to_four() {
        // ANSI GATM (1) and DEC DECHCCM (?60): 0 (not recognized) → 4 (perm reset).
        assert_eq!(decrqm_perm_reset(b"\x1b[1;0$y"), Some(b"\x1b[1;4$y".to_vec()));
        assert_eq!(decrqm_perm_reset(b"\x1b[?60;0$y"), Some(b"\x1b[?60;4$y".to_vec()));
        // A non-zero state (already answered) is left as-is.
        assert_eq!(decrqm_perm_reset(b"\x1b[1;2$y"), None);
        // Modes not in the list pass through: ANSI IRM (4, engine-supported), DEC
        // cursor-keys (?1, distinct namespace from ANSI GATM), modifiable SRM (12).
        assert_eq!(decrqm_perm_reset(b"\x1b[4;1$y"), None);
        assert_eq!(decrqm_perm_reset(b"\x1b[?1;0$y"), None);
        assert_eq!(decrqm_perm_reset(b"\x1b[12;0$y"), None);
        // Non-DECRQM replies (DA, CPR) are untouched.
        assert_eq!(decrqm_perm_reset(b"\x1b[?62;1;6c"), None);
        assert_eq!(decrqm_perm_reset(b"\x1b[3;6R"), None);
    }

    #[test]
    fn winop_report_formats_match_xterm() {
        // Text-area px == chars × cell px, so 14/16/18 stay mutually consistent.
        assert_eq!(winop_report(11, 80, 24), b"\x1b[1t".to_vec());
        assert_eq!(winop_report(13, 80, 24), b"\x1b[3;0;0t".to_vec());
        assert_eq!(
            winop_report(14, 80, 24),
            format!("\x1b[4;{};{}t", 24 * CELL_H_PX, 80 * CELL_W_PX).into_bytes()
        );
        assert_eq!(
            winop_report(16, 80, 24),
            format!("\x1b[6;{};{}t", CELL_H_PX, CELL_W_PX).into_bytes()
        );
        assert_eq!(
            winop_report(19, 80, 24),
            format!("\x1b[9;{};{}t", DISPLAY_ROWS, DISPLAY_COLS).into_bytes()
        );
    }

    #[test]
    fn decrqcra_checksum_matches_sum() {
        let (mut term, _reply_rx, _app_rx) = proxy_term(4, 2);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"AB");
        // 'A'(0x41) + 'B'(0x42) = 0x83 over the 1×2 rectangle at the top-left.
        let req = Decrqcra { pid: 1, top: Some(1), left: Some(1), bottom: Some(1), right: Some(2) };
        assert_eq!(compute_decrqcra(&term, &req), b"\x1bP1!~0083\x1b\\".to_vec());
        // Empty cells count as space (0x20): a fresh 1×2 area on row 2 = 0x40.
        let empty = Decrqcra { pid: 0, top: Some(2), left: Some(1), bottom: Some(2), right: Some(2) };
        assert_eq!(compute_decrqcra(&term, &empty), b"\x1bP0!~0040\x1b\\".to_vec());
    }

    // --- app-matrix smoke (§17) ---
    // Drives real programs through a real PTY into the VT engine (no GPU) and checks
    // the rendered grid. Ignored by default (spawns processes, ~seconds); run with:
    //   cargo test -- --ignored app_matrix_smoke
    #[test]
    #[ignore = "spawns real programs; run with --ignored"]
    fn app_matrix_smoke() {
        use std::sync::mpsc::{channel, RecvTimeoutError};
        use std::time::{Duration, Instant};

        fn have(cmd: &str) -> bool {
            std::env::var("PATH").unwrap_or_default().split(':').any(|d| {
                std::path::Path::new(d).join(cmd).exists()
            })
        }

        // Spawn `cmd args` on a PTY, feed `input` after startup, pump output into a
        // Term for up to `ms`, and return the rendered grid text.
        fn grid_after(cmd: &str, args: &[&str], input: &[u8], ms: u64) -> String {
            let (tx, rx) = channel();
            let mut pty = spawn(
                SpawnConfig {
                    shell: cmd.to_string(),
                    args: args.iter().map(|s| s.to_string()).collect(),
                    cwd: None,
                    cols: 80,
                    rows: 24,
                    env: vec![("TERM".into(), "xterm-256color".into())],
                },
                tx,
            )
            .expect("spawn");
            let mut parser: Processor = Processor::new();
            let mut term =
                Term::new(TermConfig::default(), &TermSize::new(80, 24), VoidListener);
            let start = Instant::now();
            let mut fed = input.is_empty();
            loop {
                match rx.recv_timeout(Duration::from_millis(40)) {
                    Ok(PtyEvent::Output(b)) => parser.advance(&mut term, &b),
                    Ok(PtyEvent::Exit(_)) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if !fed && start.elapsed() >= Duration::from_millis(300) {
                    let _ = pty.write(input);
                    fed = true;
                }
                if start.elapsed() >= Duration::from_millis(ms) {
                    break;
                }
            }
            let _ = pty.kill();
            build_snapshot(&term, &Theme::default(), CursorStyle::Block, true).to_text()
        }

        // (name, cmd, args, input, wait_ms, any-of expected markers)
        let cases: &[(&str, &str, &[&str], &[u8], u64, &[&str])] = &[
            ("echo", "sh", &["-c", "echo hello-matrix"], b"", 600, &["hello-matrix"]),
            ("ls", "ls", &["--color=always", "/"], b"", 800, &["usr", "bin", "etc"]),
            ("seq/wrap", "seq", &["1", "60"], b"", 800, &["60"]),
            ("python", "python3", &["-c", "print('py-ok-42')"], b"", 900, &["py-ok-42"]),
            ("vim/alt-screen", "vim", &["-u", "NONE", "-N"], b"", 1100, &["~"]),
            ("htop", "htop", &[], b"", 1300, &["CPU", "Mem", "Load", "PID", "Tasks"]),
            // §17 real-app matrix (skipped when a program isn't installed).
            ("nvim/alt-screen", "nvim", &["-u", "NONE", "-n"], b"", 1400, &["~"]),
            ("tmux/status", "tmux", &["-f", "/dev/null", "new", "-A", "-s", "m"], b"", 1400, &["[m]", "\"", "0:"]),
            ("less/pager", "less", &["/etc/os-release"], b"", 900, &["NAME", "ID=", "VERSION"]),
            ("mc", "mc", &[], b"", 1500, &["Left", "File", "Right", "Help"]),
            ("emacs -nw", "emacs", &["-nw", "-Q"], b"", 1600, &["GNU Emacs", "scratch", "Buffers"]),
            // Run interactively into a throwaway home so it draws its buffer/status UI; the
            // harness kills it after the wait (`-r /quit` would exit + clear the screen first).
            ("weechat", "weechat", &["-d", "/tmp/sampa-weechat-smoke"], b"", 2200, &["WeeChat", "weechat.org"]),
        ];

        let mut failed = Vec::new();
        for (name, cmd, args, input, ms, expect) in cases {
            if !have(cmd) {
                println!("[app-matrix] {name:<16} SKIP (‘{cmd}’ not installed)");
                continue;
            }
            let grid = grid_after(cmd, args, input, *ms);
            let ok = expect.iter().any(|m| grid.contains(m));
            let first = grid.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
            println!(
                "[app-matrix] {name:<16} {}   first-line: {:?}",
                if ok { "PASS" } else { "FAIL" },
                &first[..first.len().min(60)]
            );
            if !ok {
                failed.push(*name);
            }
        }
        assert!(failed.is_empty(), "app-matrix cases rendered no expected marker: {failed:?}");
    }

    // The "real terminal" signal contract (§3.2): the kernel line discipline turns a
    // typed ^C into SIGINT for the foreground process group. We only write bytes.
    #[test]
    #[ignore = "spawns a real process; run with --ignored"]
    fn ctrl_c_sends_sigint() {
        use std::sync::mpsc::{channel, RecvTimeoutError};
        use std::time::{Duration, Instant};

        let (tx, rx) = channel();
        let mut pty = spawn(
            SpawnConfig {
                shell: "sleep".into(),
                args: vec!["30".into()],
                cwd: None,
                cols: 80,
                rows: 24,
                env: vec![],
            },
            tx,
        )
        .expect("spawn");

        std::thread::sleep(Duration::from_millis(300));
        pty.write(b"\x03").expect("write ^C"); // → line discipline → SIGINT

        let mut exited = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(PtyEvent::Exit(_)) => {
                    exited = true;
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let _ = pty.kill();
        assert!(exited, "^C did not terminate `sleep` — SIGINT was not delivered");
    }

    // The resize contract (§3.3): `pty.resize` sets the slave winsize (TIOCSWINSZ),
    // the kernel delivers SIGWINCH, and the child observes the new dimensions.
    #[test]
    #[ignore = "spawns a real process; run with --ignored"]
    fn resize_reaches_child() {
        use std::sync::mpsc::{channel, RecvTimeoutError};
        use std::time::{Duration, Instant};

        let (tx, rx) = channel();
        let mut pty = spawn(
            SpawnConfig {
                shell: "sh".into(),
                args: vec!["-c".into(), "while true; do stty size; sleep 0.2; done".into()],
                cwd: None,
                cols: 80,
                rows: 24,
                env: vec![("TERM".into(), "xterm-256color".into())],
            },
            tx,
        )
        .expect("spawn");

        std::thread::sleep(Duration::from_millis(400));
        pty.resize(100, 30, 0, 0).expect("resize"); // cols=100, rows=30

        let mut out = String::new();
        let deadline = Instant::now() + Duration::from_millis(1400);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(PtyEvent::Output(b)) => out.push_str(&String::from_utf8_lossy(&b)),
                Ok(PtyEvent::Exit(_)) => break,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let _ = pty.kill();
        assert!(out.contains("24 80"), "expected initial 24x80; got {out:?}");
        assert!(out.contains("30 100"), "child never saw the resize; got {out:?}");
    }
}
