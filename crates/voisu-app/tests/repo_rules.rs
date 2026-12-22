//! Repository rules that used to be prose. Each test scans the checkout, so a
//! change that breaks a rule fails here instead of relying on a reader.

use std::fs;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(path: &str) -> String {
    let path = root().join(path);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Every file under `dir` whose extension is in `extensions`.
fn files(dir: &Path, extensions: &[&str], found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display())) {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            let name = entry.file_name();
            if name != "target" && name != "node_modules" && name != "whisper.cpp" {
                files(&path, extensions, found);
            }
        } else if kind.is_file()
            && path
                .extension()
                .is_some_and(|ext| extensions.iter().any(|wanted| ext == *wanted))
        {
            found.push(path);
        }
    }
}

fn sources(dir: &str, extensions: &[&str]) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    files(&root().join(dir), extensions, &mut found);
    assert!(!found.is_empty(), "no {extensions:?} files under {dir}");
    found
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path).unwrap();
            (path, text)
        })
        .collect()
}

/// People use the interface and agents use the command line, so a setting that
/// is missing from either one is not finished.
#[test]
fn every_setting_is_in_both_the_cli_and_the_tui() {
    let config = read("crates/voisu-app/src/config.rs");
    let cli = read("crates/voisu-app/src/bin/voisu.rs");
    let tui: String = sources("crates/voisu-app/src/tui", &["rs"])
        .into_iter()
        .map(|(_, text)| text)
        .collect();

    let mut settings = Vec::new();
    for line in config.lines() {
        if let Some(rest) = line.strip_prefix("pub fn set_") {
            let name = rest.split('(').next().unwrap();
            // Switches share one setter; the variants are checked below.
            if name != "switch" {
                settings.push((
                    format!("set_{name}"),
                    vec![format!("set_{name}("), format!("parse_{name}(")],
                    vec![format!("set_{name}(")],
                ));
            }
        }
    }
    let switches = config
        .split_once("pub enum Switch {")
        .and_then(|(_, rest)| rest.split_once("\n}"))
        .expect("config.rs declares `pub enum Switch`")
        .0;
    for variant in switches
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .filter_map(|line| line.strip_suffix(','))
    {
        let used = vec![format!("Switch::{variant}")];
        settings.push((format!("Switch::{variant}"), used.clone(), used));
    }
    assert!(settings.len() >= 10, "found only {settings:?}");

    let missing = settings
        .iter()
        .flat_map(|(name, in_cli, in_tui)| {
            let absent = |text: &str, any: &[String]| !any.iter().any(|call| text.contains(call));
            [
                absent(&cli, in_cli).then(|| format!("{name}: no CLI command (bin/voisu.rs)")),
                absent(&tui, in_tui).then(|| format!("{name}: no TUI row (src/tui/)")),
            ]
        })
        .flatten()
        .collect::<Vec<_>>();
    assert!(
        missing.is_empty(),
        "a Linux setting needs a CLI command and a TUI row:\n{}",
        missing.join("\n")
    );
}

/// Dropping one of these from CI would let broken code merge with green checks.
#[test]
fn ci_keeps_its_required_gates() {
    let ci = read(".github/workflows/ci.yml");
    for command in [
        "cargo nextest run --workspace --locked",
        "cargo test --manifest-path tools/transcript-quality/Cargo.toml --locked",
        "cargo clippy --all-targets --workspace --locked -- -D warnings",
        "cargo clippy --workspace --all-targets --features overlay --locked -- -D warnings",
        "cargo fmt --all -- --check",
        "RUSTDOCFLAGS=\"-D warnings\" cargo doc --no-deps --locked",
        "dtolnay/rust-toolchain@1.92.0",
        "bash packaging/tests/local-asr-release-gate.sh",
    ] {
        assert!(ci.contains(command), "ci.yml must run `{command}`");
    }
}

/// Local formatting ships on; cloud Goal formatting stays host-only.
#[test]
fn packaged_units_ship_dpr_and_never_qwen_formatting() {
    let unit = read("packaging/voisu.service");
    assert!(
        unit.lines()
            .any(|line| line == "Environment=VOISU_ENABLE_DPR=1"),
        "packaging/voisu.service must set VOISU_ENABLE_DPR=1"
    );
    for (path, text) in sources("packaging", &["service", "conf", "spec", "desktop"]) {
        assert!(
            !text.contains("VOISU_ENABLE_QWEN_FORMAT"),
            "{} must not set VOISU_ENABLE_QWEN_FORMAT",
            path.display()
        );
    }
}

/// The normal path uses portals, the compositor or the Shell extension (ADR
/// 0004). Raw input devices would need privileges Voisu must not ask for.
#[test]
fn nothing_shipped_uses_raw_input_devices() {
    // Split so this file does not match itself.
    let banned = [
        concat!("/dev/", "uinput"),
        concat!("/dev/", "input"),
        concat!("ydo", "tool"),
    ];
    let mut shipped = sources("crates", &["rs", "toml"]);
    shipped.extend(sources(
        "packaging",
        &["service", "spec", "sh", "install", "rules"],
    ));
    for (path, text) in shipped {
        for word in banned {
            assert!(!text.contains(word), "{} uses {word}", path.display());
        }
    }
}

/// WCAG relative luminance of `#RRGGBB`.
fn luminance(hex: &str) -> f64 {
    let channel = |at: usize| {
        let value = f64::from(u8::from_str_radix(&hex[at..at + 2], 16).unwrap()) / 255.0;
        if value <= 0.040_45 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(0) + 0.7152 * channel(2) + 0.0722 * channel(4)
}

#[test]
fn overlay_text_contrast_is_at_least_4_5_to_1() {
    let overlay = read("crates/voisu-app/src/bin/voisu-overlay.rs");
    let surface = overlay
        .split_once(".capsule { background: rgba(")
        .and_then(|(_, rest)| rest.split_once(')'))
        .expect("the capsule sets its background")
        .0
        .split(',')
        .take(3)
        .map(|value| format!("{:02X}", value.trim().parse::<u8>().unwrap()))
        .collect::<String>();
    let colours = overlay
        .split(" color: #")
        .skip(1)
        .map(|rest| &rest[..6])
        .collect::<Vec<_>>();
    assert!(colours.len() >= 5, "found only {colours:?}");
    for colour in colours {
        let ratio = (luminance(colour) + 0.05) / (luminance(&surface) + 0.05);
        assert!(ratio >= 4.5, "#{colour} on #{surface} is {ratio:.2}:1");
    }
}

/// Relative links in the tracked Markdown still point at something. A link into
/// `internal/` works only for maintainers, who have that private folder.
#[test]
fn markdown_links_resolve() {
    let mut pages = Vec::new();
    for dir in ["docs", "packaging", "tools"] {
        files(&root().join(dir), &["md"], &mut pages);
    }
    for entry in fs::read_dir(root()).unwrap() {
        let path = entry.unwrap().path();
        // AGENTS.md and CLAUDE.md are private links into another repository.
        if path.extension().is_some_and(|ext| ext == "md") && !path.is_symlink() {
            pages.push(path);
        }
    }
    let mut broken = Vec::new();
    for page in pages {
        let text = fs::read_to_string(&page).unwrap();
        for target in text
            .split("](")
            .skip(1)
            .filter_map(|rest| rest.split(')').next())
        {
            let target = target.split(['#', ' ']).next().unwrap();
            if target.is_empty() || target.contains(':') || target.starts_with('<') {
                continue;
            }
            let private = target.trim_start_matches("../").starts_with("internal/");
            if private || !page.parent().unwrap().join(target).exists() {
                broken.push(format!("{}: {target}", page.display()));
            }
        }
    }
    assert!(broken.is_empty(), "dead links:\n{}", broken.join("\n"));
}
