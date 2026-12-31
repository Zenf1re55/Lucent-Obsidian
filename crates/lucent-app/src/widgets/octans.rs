//! The Octans tile: wireless peripheral battery (mouse, keyboard, headset, controller), read from Octans' CLI
//! (`octans-cli.exe list --json`) on a quiet background thread. A click opens Octans' tray panel.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::ui::{AMBER, GREEN, RED, Ui, glyph};
use super::{Act, Cx, DockWidget, Span};
use crate::ui::paint::Align;

/// Octans' CLI, installed beside its tray app.
const CLI_REL: &str = r"Programs\Octans\octans-cli.exe";
/// The tray app itself, opened on a click.
const APP_REL: &str = r"Programs\Octans\Octans.exe";
/// Seconds between battery reads.
const POLL: u64 = 15;
/// A CLI read that takes longer than this counts as stuck and is killed.
const READ_LIMIT: Duration = Duration::from_secs(10);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A peripheral with battery data, kept to what the tile draws.
#[derive(Clone)]
struct Dev {
    g: char,
    name: String,
    battery: i64,
    charging: bool,
}

fn octans_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|l| std::path::PathBuf::from(l))
}

fn cli_path() -> Option<std::path::PathBuf> {
    octans_dir().map(|p| p.join(CLI_REL)).filter(|p| p.exists())
}

/// One device row of Octans' JSON.
fn dev_of(v: &serde_json::Value) -> Option<Dev> {
    let battery = v.get("battery_percent")?.as_i64()?;
    let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("");
    let conn = v.get("conn").and_then(|c| c.as_str()).unwrap_or("");
    let g = match (kind, conn) {
        ("keyboard", _) => glyph::KEYBOARD,
        ("headset", _) | ("controller", _) => glyph::VOLUME[2],
        ("mouse", "bluetooth") => glyph::BLUETOOTH,
        _ => glyph::BATTERY,
    };
    Some(Dev {
        g,
        name: v.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
        battery,
        charging: v.get("power_state").and_then(|p| p.as_str()) == Some("charging"),
    })
}

/// Read all of `child`'s stdout, giving up after `limit` (the caller kills the process then).
fn read_with_timeout(child: &mut std::process::Child, limit: Duration) -> Option<String> {
    let mut out = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let start = Instant::now();
    loop {
        match rx.try_recv() {
            Ok(s) => return Some(s),
            Err(mpsc::TryRecvError::Disconnected) => return None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if child.try_wait().map_or(true, |s| s.is_some()) {
            // Exited: the pipe ends, so the reader is done or about to be.
            return rx.recv().ok();
        }
        if start.elapsed() > limit {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Ask the CLI once.
fn query() -> Vec<Dev> {
    let Some(cli) = cli_path() else { return Vec::new() };
    let Ok(mut child) = Command::new(&cli)
        .args(["list", "--json"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let Some(text) = read_with_timeout(&mut child, READ_LIMIT) else {
        let _ = child.kill();
        let _ = child.wait();
        return Vec::new();
    };
    let _ = child.wait();
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("devices").and_then(|d| d.as_array()).map(|a| a.iter().filter_map(dev_of).collect()))
        .unwrap_or_default()
}

/// The devices' latest battery readings, refreshed by the one background thread.
fn devs() -> Arc<Vec<Dev>> {
    static DEVS: OnceLock<Mutex<Arc<Vec<Dev>>>> = OnceLock::new();
    static STARTED: OnceLock<()> = OnceLock::new();
    let list = DEVS.get_or_init(|| Mutex::new(Arc::new(Vec::new())));
    if STARTED.set(()).is_ok() {
        std::thread::spawn(|| loop {
            let read = Arc::new(query());
            if let Some(list) = DEVS.get()
                && let Ok(mut guard) = list.lock()
            {
                *guard = read;
            }
            std::thread::sleep(Duration::from_secs(POLL));
        });
    }
    list.lock().map(|g| g.clone()).unwrap_or_default()
}

/// A battery's colour: charging green, low red, getting there amber, otherwise the text colour.
fn color_of(d: &Dev, text_c: lucent_render::Rgba) -> lucent_render::Rgba {
    if d.charging {
        GREEN
    } else if d.battery < 20 {
        RED
    } else if d.battery < 40 {
        AMBER
    } else {
        text_c
    }
}

/// A device name that fits a cell (names like « 2.4G Wireless Receiver » are cut).
fn short(name: &str) -> String {
    const MAX: usize = 14;
    if name.chars().count() <= MAX {
        return name.to_string();
    }
    let mut s: String = name.chars().take(MAX).collect();
    s.push('…');
    s
}

pub struct Octans;

impl DockWidget for Octans {
    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], span: Span) {
        let cx = ui.cx;
        let devs = devs();
        let clickable = octans_dir().map(|p| p.join(APP_REL).exists()).unwrap_or(false);
        if ui.card(r, clickable) && clickable
            && let Some(root) = octans_dir()
        {
            ui.act(Act::Launch(root.join(APP_REL).to_string_lossy().into_owned()));
        }
        let (text_c, muted, font, small) = (cx.theme.text, cx.theme.muted, cx.size.font, cx.size.small);
        let cy = r[1] + r[3] / 2.0;
        let Some(low) = devs.iter().min_by_key(|d| d.battery) else {
            // No Octans, or no readings yet: the tile keeps its shape, quietly.
            ui.glyph(glyph::BATTERY, 16.0, ui.at(r, 8.0, 16.0) + 8.0, cy, muted);
            let w = r[2] - 40.0;
            ui.label_ltr("–", font, 600, ui.at(r, 32.0, w), w, cy, Align::End, muted);
            return;
        };
        if span == Span::One {
            let color = color_of(low, text_c);
            let g = if low.charging { glyph::CHARGING } else { low.g };
            ui.glyph(g, 16.0, ui.at(r, 8.0, 16.0) + 8.0, cy, color);
            let value = format!("{}%", low.battery);
            let w = r[2] - 40.0;
            ui.label_ltr(&value, font, 600, ui.at(r, 32.0, w), w, cy, Align::End, color);
            return;
        }
        // Wide: every device in a row, icon, name and level, lowest first.
        let pad = 10.0;
        let mut devs = Vec::clone(&devs);
        devs.sort_by_key(|d| d.battery);
        let devs = &devs[..devs.len().min(4)];
        let n = devs.len().max(1) as f32;
        let cell = (r[2] - pad * 2.0) / n;
        for (i, d) in devs.iter().enumerate() {
            let x = if cx.rtl {
                r[0] + r[2] - pad - (i as f32 + 1.0) * cell
            } else {
                r[0] + pad + i as f32 * cell
            };
            let color = color_of(d, text_c);
            ui.glyph(if d.charging { glyph::CHARGING } else { d.g }, 14.0, x + 9.0, cy, color);
            let label = format!("{} {}%", short(&d.name), d.battery);
            let tx = x + 21.0;
            let tw = cell - 26.0;
            let size = (small * tw / ui.measure(&label, small, 600).max(1.0)).clamp(small * 0.65, small);
            ui.label_ltr(&label, size, 600, tx, tw, cy, Align::Start, color);
        }
    }

    fn tick(&self, _cx: &Cx, _open: bool) -> Option<f32> {
        Some(POLL as f32)
    }
}

pub fn make(id: &str) -> Option<Box<dyn DockWidget>> {
    Some(match id {
        "octans" => Box::new(Octans),
        _ => return None,
    })
}
