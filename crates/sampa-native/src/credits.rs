//! `sampa2 help credits`: the third-party software Sampa is built on, with each project's
//! licence and home page. Hand-kept rather than generated (Cargo.lock has no licences), so a
//! test checks that every external crate in this crate's `[dependencies]` is listed here.

use std::fmt::Write as _;

/// One credited project: its name, what Sampa uses it for, its licence (SPDX) and home page.
struct Credit {
    name: &'static str,
    role: &'static str,
    license: &'static str,
    url: &'static str,
}

const fn c(name: &'static str, role: &'static str, license: &'static str, url: &'static str) -> Credit {
    Credit { name, role, license, url }
}

/// The credits, grouped under a heading each. Direct dependencies of this crate and of the
/// shared core crates, plus the libraries doing the heavy lifting underneath them (text
/// shaping, the VT parser) that would otherwise go unnamed.
const SECTIONS: &[(&str, &[Credit])] = &[
    (
        "GRAPHICS AND TEXT",
        &[
            c("wgpu", "GPU rendering", "MIT OR Apache-2.0", "https://github.com/gfx-rs/wgpu"),
            c("winit", "Windows, input and the event loop", "Apache-2.0", "https://github.com/rust-windowing/winit"),
            c("glyphon", "Text rendering on wgpu", "MIT OR Apache-2.0 OR Zlib", "https://github.com/grovesNL/glyphon"),
            c("cosmic-text", "Text layout and font fallback", "MIT OR Apache-2.0", "https://github.com/pop-os/cosmic-text"),
            c("swash", "Glyph rasterisation", "Apache-2.0 OR MIT", "https://github.com/dfrg/swash"),
            c("harfrust", "Text shaping (a HarfBuzz port)", "MIT", "https://github.com/harfbuzz/harfrust"),
            c("fontdb", "System font discovery", "MIT", "https://github.com/RazrFalcon/fontdb"),
            c("image", "PNG and JPEG decoding for inline images", "MIT OR Apache-2.0", "https://github.com/image-rs/image"),
        ],
    ),
    (
        "TERMINAL",
        &[
            c("alacritty_terminal", "Terminal emulation: grid, scrollback, VT state", "Apache-2.0", "https://github.com/alacritty/alacritty"),
            c("vte", "Escape-sequence parser", "Apache-2.0 OR MIT", "https://github.com/alacritty/vte"),
            c("portable-pty", "Pseudo-terminals (from WezTerm)", "MIT", "https://github.com/wez/wezterm"),
        ],
    ),
    (
        "DESKTOP INTEGRATION",
        &[
            c("arboard", "Clipboard (X11 and Wayland)", "MIT OR Apache-2.0", "https://github.com/1Password/arboard"),
            c("accesskit", "Accessibility tree for screen readers", "MIT OR Apache-2.0", "https://github.com/AccessKit/accesskit"),
            c("accesskit_winit", "AccessKit adapter for winit", "Apache-2.0", "https://github.com/AccessKit/accesskit"),
            c("ureq", "HTTP client for the opt-in URL preview and AI", "MIT OR Apache-2.0", "https://github.com/algesten/ureq"),
        ],
    ),
    (
        "RUST FOUNDATIONS",
        &[
            c("serde", "Serialisation framework", "MIT OR Apache-2.0", "https://github.com/serde-rs/serde"),
            c("serde_json", "JSON", "MIT OR Apache-2.0", "https://github.com/serde-rs/json"),
            c("toml", "The config file format", "MIT OR Apache-2.0", "https://github.com/toml-rs/toml"),
            c("anyhow", "Error handling", "MIT OR Apache-2.0", "https://github.com/dtolnay/anyhow"),
            c("base64", "Base64 for OSC 52 and inline images", "MIT OR Apache-2.0", "https://github.com/marshallpierce/rust-base64"),
            c("bytemuck", "Safe casts for GPU buffers", "Zlib OR Apache-2.0 OR MIT", "https://github.com/Lokathor/bytemuck"),
            c("pollster", "Blocking on async GPU setup", "Apache-2.0 OR MIT", "https://github.com/zesterer/pollster"),
            c("libc", "Bindings to the C library", "MIT OR Apache-2.0", "https://github.com/rust-lang/libc"),
        ],
    ),
    (
        "IDEAS AND SERVICES",
        &[
            c(
                "zsh-help-complete",
                "The idea behind option completion from --help",
                "MIT",
                "https://github.com/tanaydin/zsh-help-complete",
            ),
            c("Claude API (Anthropic)", "The opt-in AI helpers, off by default", "", "https://www.anthropic.com"),
        ],
    ),
];

/// Every crate name credited above, for the test that keeps the list in step with Cargo.toml.
#[cfg(test)]
fn credited_names() -> impl Iterator<Item = &'static str> {
    SECTIONS.iter().flat_map(|(_, cs)| cs.iter().map(|c| c.name))
}

/// The credits page `sampa2 help credits` prints. `bold` styles headings and names (only on
/// a terminal, and not under `NO_COLOR`). Lines stay within 80 columns.
pub fn credits(bold: bool) -> String {
    let style = |s: &str| if bold { format!("\x1b[1m{s}\x1b[0m") } else { s.to_string() };
    let mut out = String::new();

    let _ = writeln!(out, "{}", style(&format!("Sampa terminal {} — credits", env!("CARGO_PKG_VERSION"))));
    out.push('\n');
    out.push_str(
        "  Sampa is free software under the MIT License, and it stands on the work of\n  \
         the open-source projects below. Thank you to everyone who builds them.\n\n",
    );

    for (heading, credits) in SECTIONS {
        let _ = writeln!(out, "{}", style(heading));
        for c in *credits {
            let _ = writeln!(out, "  {} — {}", style(c.name), c.role);
            match c.license {
                "" => {
                    let _ = writeln!(out, "    {}", c.url);
                }
                lic => {
                    let _ = writeln!(out, "    {lic} · {}", c.url);
                }
            }
        }
        out.push('\n');
    }

    let _ = writeln!(out, "{}", style("COMMAND-LINE TOOLS"));
    out.push_str(
        "  The enhance views and the man panel read the output of tools you already\n  \
         have: man, ps, du, df, free, uptime, ping, ss, git, gh, cargo, npm, docker,\n  \
         kubectl, helm and aws. None of them ships with Sampa; thanks to their authors.\n\n",
    );

    let _ = writeln!(out, "{}", style("MORE"));
    out.push_str(
        "  The crates above pull in others of their own. Cargo.lock in the source lists\n  \
         every one with its exact version:\n    \
         https://github.com/mpbarbosa/sampa2_graphics_terminal\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every external crate this binary depends on directly is credited, so adding a
    // dependency without crediting it turns this red. The `sampa-*` and `pty-core` crates
    // are Sampa's own (the shared headless core), so they are not third-party.
    #[test]
    fn every_direct_dependency_is_credited() {
        let manifest = include_str!("../Cargo.toml");
        let deps = manifest
            .split("[dependencies]")
            .nth(1)
            .expect("Cargo.toml has a [dependencies] table")
            .split("\n[")
            .next()
            .unwrap();
        let names: Vec<&str> = deps
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| l.split('=').next().map(str::trim))
            .filter(|n| !n.starts_with("sampa-") && *n != "pty-core")
            .collect();
        assert!(names.len() >= 10, "parsed too few dependencies: {names:?}");
        let credited: Vec<&str> = credited_names().collect();
        for n in names {
            assert!(credited.contains(&n), "dependency {n} is missing from `sampa2 help credits`");
        }
    }

    #[test]
    fn credits_page_is_plain_narrow_and_complete() {
        let page = credits(false);
        assert!(page.starts_with(&format!("Sampa terminal {} — credits", env!("CARGO_PKG_VERSION"))));
        for name in credited_names() {
            assert!(page.contains(&format!("  {name} — ")), "page misses {name}");
        }
        assert!(page.contains("Apache-2.0 · https://github.com/alacritty/alacritty"));
        assert!(!page.contains('\x1b')); // plain when not styled
        assert!(page.lines().all(|l| l.chars().count() <= 80), "a credits line is too wide");
        assert!(credits(true).contains("\x1b[1mTERMINAL\x1b[0m"));
    }
}
