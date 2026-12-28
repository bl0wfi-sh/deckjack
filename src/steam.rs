//! Adding deckjack to the Steam library as a non-Steam game, with generated
//! artwork. Steam rewrites shortcuts.vdf while it runs, so it must be closed
//! while we edit it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::canvas::{Canvas, color, lerp};
use crate::vdf::{self, Node};

/// Library entries: (name, launch options, artwork subtitle). One entry;
/// the choices live in its start menu.
pub const ENTRIES: [(&str, &str, &str); 1] = [("DeckJack", "run", "")];

/// Entries older versions added, removed on install and uninstall.
const LEGACY: [&str; 2] = ["DeckJack Generic", "DeckJack Screen"];

fn all_names() -> impl Iterator<Item = &'static str> {
    ENTRIES.iter().map(|e| e.0).chain(LEGACY)
}

fn remove_art(config_dir: &Path, exe_quoted: &str, name: &str) {
    let id = shortcut_id(exe_quoted, name);
    for suffix in ["p.png", ".png", "_hero.png", "_icon.png", "_logo.png"] {
        let _ = fs::remove_file(config_dir.join("grid").join(format!("{id}{suffix}")));
    }
}

fn steam_root() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    [".local/share/Steam", ".steam/steam", ".steam/root"]
        .iter()
        .map(|p| home.join(p))
        .find(|p| p.join("userdata").is_dir())
}

/// userdata/<accountid>/config directories for every real account.
pub fn user_config_dirs() -> Vec<PathBuf> {
    let Some(root) = steam_root() else {
        return vec![];
    };
    let Ok(d) = fs::read_dir(root.join("userdata")) else {
        return vec![];
    };
    let mut v: Vec<PathBuf> = d
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n != "0" && n.chars().all(|c| c.is_ascii_digit())
        })
        .map(|e| e.path().join("config"))
        .collect();
    v.sort();
    v
}

pub fn steam_running() -> bool {
    let Ok(d) = fs::read_dir("/proc") else {
        return false;
    };
    d.flatten().any(|e| {
        fs::read_to_string(e.path().join("comm"))
            .map(|c| c.trim() == "steam")
            .unwrap_or(false)
    })
}

pub fn shutdown_steam() -> bool {
    let _ = Command::new("steam").arg("-shutdown").status();
    let deadline = Instant::now() + Duration::from_secs(45);
    while steam_running() {
        if Instant::now() > deadline {
            return false;
        }
        sleep(Duration::from_millis(500));
    }
    // Give it a moment to finish flushing files.
    sleep(Duration::from_secs(2));
    true
}

/// The id Steam derives for a shortcut, used for artwork file names.
pub fn shortcut_id(exe_quoted: &str, name: &str) -> u32 {
    crc32fast::hash(format!("{exe_quoted}{name}").as_bytes()) | 0x8000_0000
}

fn is_ours(entry: &Node, exe_quoted: &str) -> bool {
    let exe = entry.get("Exe").and_then(|n| n.str()).unwrap_or_default();
    let name = entry
        .get("AppName")
        .and_then(|n| n.str())
        .unwrap_or_default();
    exe == exe_quoted.as_bytes() || all_names().any(|n| name == n.as_bytes())
}

fn load(path: &Path) -> io::Result<(Vec<u8>, Node)> {
    match fs::read(path) {
        Ok(b) => vdf::parse(&b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Ok((b"shortcuts".to_vec(), Node::Map(vec![])))
        }
        Err(e) => Err(e),
    }
}

fn save(path: &Path, key: &[u8], root: &Node) -> io::Result<()> {
    let bytes = vdf::serialize(key, root);
    if path.exists() {
        let _ = fs::copy(path, path.with_extension("vdf.deckjack-backup"));
    }
    let tmp = path.with_extension("vdf.tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(tmp, path)
}

/// Remove our entries and renumber the rest ("0", "1", ...).
fn without_ours(root: &Node, exe_quoted: &str) -> Vec<(Vec<u8>, Node)> {
    root.map()
        .map(|m| {
            m.iter()
                .filter(|(_, e)| !is_ours(e, exe_quoted))
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(i, (_, e))| (i.to_string().into_bytes(), e))
        .collect()
}

fn s(k: &str, v: &str) -> (Vec<u8>, Node) {
    (k.as_bytes().to_vec(), Node::Str(v.as_bytes().to_vec()))
}

fn i(k: &str, v: i32) -> (Vec<u8>, Node) {
    (k.as_bytes().to_vec(), Node::Int(v))
}

/// Add (or refresh) all deckjack entries. Returns (name, shortcut id).
pub fn add_shortcuts(config_dir: &Path, exe: &Path) -> io::Result<Vec<(&'static str, u32)>> {
    let exe_quoted = format!("\"{}\"", exe.display());
    let start_dir = format!("\"{}\"", exe.parent().unwrap_or(Path::new("/")).display());
    let grid = config_dir.join("grid");
    fs::create_dir_all(&grid)?;

    let path = config_dir.join("shortcuts.vdf");
    let (key, root) = load(&path)?;
    let mut items = without_ours(&root, &exe_quoted);
    for name in LEGACY {
        remove_art(config_dir, &exe_quoted, name);
    }
    let mut added = Vec::new();
    for (name, launch, subtitle) in ENTRIES {
        let id = shortcut_id(&exe_quoted, name);
        write_art(&grid, id, subtitle)?;
        let icon = grid.join(format!("{id}_icon.png"));
        let entry = Node::Map(vec![
            i("appid", id as i32),
            s("AppName", name),
            s("Exe", &exe_quoted),
            s("StartDir", &start_dir),
            s("icon", &icon.display().to_string()),
            s("ShortcutPath", ""),
            s("LaunchOptions", launch),
            i("IsHidden", 0),
            i("AllowDesktopConfig", 1),
            i("AllowOverlay", 1),
            i("OpenVR", 0),
            i("Devkit", 0),
            s("DevkitGameID", ""),
            i("DevkitOverrideAppID", 0),
            i("LastPlayTime", 0),
            s("FlatpakAppID", ""),
            (b"tags".to_vec(), Node::Map(vec![])),
        ]);
        items.push((items.len().to_string().into_bytes(), entry));
        added.push((name, id));
    }
    save(&path, &key, &Node::Map(items))?;
    Ok(added)
}

/// Remove every deckjack entry and its artwork. Returns how many were removed.
pub fn remove_shortcuts(config_dir: &Path, exe: &Path) -> io::Result<usize> {
    let exe_quoted = format!("\"{}\"", exe.display());
    for name in all_names() {
        remove_art(config_dir, &exe_quoted, name);
    }
    let path = config_dir.join("shortcuts.vdf");
    if !path.exists() {
        return Ok(0);
    }
    let (key, root) = load(&path)?;
    let before = root.map().map(|m| m.len()).unwrap_or(0);
    let items = without_ours(&root, &exe_quoted);
    let removed = before - items.len();
    if removed > 0 {
        save(&path, &key, &Node::Map(items))?;
    }
    Ok(removed)
}

// ---------------------------------------------------------------------------
// Artwork

fn pad_glyph(c: &mut Canvas, cx: i32, cy: i32, u: i32) {
    // A stylised handheld: body, two sticks, d-pad, face buttons.
    c.rect(cx - 11 * u, cy - 4 * u, 22 * u, 8 * u, 0x2a3346);
    c.circle(cx - 11 * u, cy, 4 * u, 0x2a3346);
    c.circle(cx + 11 * u, cy, 4 * u, 0x2a3346);
    c.rect(cx - 6 * u, cy - 3 * u, 12 * u, 6 * u, 0x0e1219);
    c.circle(cx - 9 * u, cy - u, u + u / 2, color::TEXT);
    c.circle(cx + 9 * u, cy - u, u + u / 2, color::TEXT);
    c.rect(cx - 13 * u, cy + u, 3 * u, u, color::DIM);
    c.rect(cx - 12 * u, cy, u, 3 * u, color::DIM);
    c.circle(cx + 12 * u, cy + u, u / 2 + 1, color::ACCENT);
    c.circle(cx + 13 * u, cy + 2 * u, u / 2 + 1, color::ACCENT);
}

fn art(
    w: i32,
    h: i32,
    title_scale: i32,
    glyph_unit: i32,
    glyph_y: i32,
    text_y: i32,
    sub: &str,
) -> Canvas {
    let mut c = Canvas::new(w, h);
    for y in 0..h {
        let c0 = lerp(0x16304f, 0x0b0e14, y as f32 / h as f32);
        c.rect(0, y, w, 1, c0);
    }
    // a USB-C cable running to the right edge
    c.rect(
        w / 2 + 15 * glyph_unit,
        glyph_y - glyph_unit / 2,
        w,
        glyph_unit,
        color::ACCENT,
    );
    pad_glyph(&mut c, w / 2, glyph_y, glyph_unit);
    if title_scale > 0 {
        c.text_centered(w / 2, text_y, "DECKJACK", title_scale, color::TEXT);
        if !sub.is_empty() {
            let y = text_y + 10 * title_scale;
            c.text_centered(w / 2, y, sub, (title_scale / 2).max(1), color::ACCENT);
        }
    }
    c
}

pub fn write_art(grid: &Path, id: u32, sub: &str) -> io::Result<()> {
    let set = [
        (format!("{id}p.png"), art(600, 900, 9, 14, 360, 540, sub)),
        (format!("{id}.png"), art(920, 430, 8, 9, 130, 250, sub)),
        (format!("{id}_hero.png"), art(1920, 620, 0, 16, 310, 0, "")),
        (format!("{id}_icon.png"), {
            let mut c = Canvas::new(256, 256);
            c.vgradient(0x16304f, 0x0b0e14);
            pad_glyph(&mut c, 128, 128, 7);
            c
        }),
    ];
    for (name, canvas) in set {
        fs::write(grid.join(name), canvas.to_png())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_is_idempotent_and_remove_keeps_others() {
        let dir = std::env::temp_dir().join(format!("deckjack-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let other = Node::Map(vec![
            s("AppName", "Some Other Game"),
            s("Exe", "\"/usr/bin/other\""),
            i("appid", 42),
        ]);
        // An entry from an older version (different launch options).
        let legacy = Node::Map(vec![
            s("AppName", "DeckJack Generic"),
            s("Exe", "\"/home/.deckjack/bin/deckjack\""),
            s("LaunchOptions", "run --mode generic"),
        ]);
        let root = Node::Map(vec![
            (b"0".to_vec(), other.clone()),
            (b"1".to_vec(), legacy),
        ]);
        fs::write(
            dir.join("shortcuts.vdf"),
            vdf::serialize(b"shortcuts", &root),
        )
        .unwrap();

        let exe = Path::new("/home/.deckjack/bin/deckjack");
        let a1 = add_shortcuts(&dir, exe).unwrap();
        let a2 = add_shortcuts(&dir, exe).unwrap();
        assert_eq!(a1, a2);
        assert_eq!(a1.len(), ENTRIES.len());
        let id1 = a1[0].1;
        let (_, n) = vdf::parse(&fs::read(dir.join("shortcuts.vdf")).unwrap()).unwrap();
        let m = n.map().unwrap();
        assert_eq!(
            m.len(),
            1 + ENTRIES.len(),
            "re-install must not duplicate entries"
        );
        assert_eq!(m[0].1, other);
        assert_eq!(m[1].0, b"1");
        assert_eq!(m[1].1.get("appid"), Some(&Node::Int(id1 as i32)));
        assert!(dir.join(format!("grid/{id1}p.png")).exists());

        assert_eq!(remove_shortcuts(&dir, exe).unwrap(), ENTRIES.len());
        let (_, n) = vdf::parse(&fs::read(dir.join("shortcuts.vdf")).unwrap()).unwrap();
        assert_eq!(n.map().unwrap(), &vec![(b"0".to_vec(), other)]);
        assert!(!dir.join(format!("grid/{id1}p.png")).exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod art_preview {
    /// `DECKJACK_ART_DIR=/some/dir cargo test -- --ignored art` writes the artwork.
    #[test]
    #[ignore]
    fn art() {
        let dir = std::path::PathBuf::from(std::env::var("DECKJACK_ART_DIR").unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        super::write_art(&dir, 1, "").unwrap();
    }
}
