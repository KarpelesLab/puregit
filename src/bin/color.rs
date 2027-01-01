//! Git color settings, color slots and ANSI SGR sequences.
use super::*;
use puregit::config::Config;
use std::io::IsTerminal;

pub(super) const RESET: &str = "\x1b[m";

pub(super) fn terminal() -> bool {
    terminal_for(std::io::stdout().is_terminal())
}

// --get-colorbool can override isatty(1), but TERM and the pager still apply.
pub(super) fn terminal_for(tty: bool) -> bool {
    (tty || std::env::var("GIT_PAGER_IN_USE").is_ok_and(|s| status_bool(&s) == Some(true)))
        && std::env::var("TERM").is_ok_and(|v| v != "dumb")
}

pub(super) fn enabled(value: &str, tty: bool) -> Result<bool, Fail> {
    match value.to_ascii_lowercase().as_str() {
        "always" => Ok(true),
        "never" => Ok(false),
        "auto" => Ok(tty),
        _ => status_bool(value)
            .map(|enabled| enabled && tty)
            .ok_or_else(|| Fail::Usage(format!("error: invalid color value: {value}"))),
    }
}

pub(super) fn use_color(cfg: &Config, name: &str) -> Result<bool, Fail> {
    enabled(
        cfg.get("color", None, name)
            .or_else(|| cfg.get("color", None, "ui"))
            .unwrap_or("auto"),
        terminal(),
    )
}

fn channel(value: &str, bg: bool) -> Option<String> {
    let base = if bg { 40 } else { 30 };
    if value == "normal" || value == "-1" {
        return Some(String::new());
    }
    if let Some(rgb) = value
        .strip_prefix('#')
        .filter(|s| s.len() == 6 && s.is_ascii())
    {
        let rgb = u32::from_str_radix(rgb, 16).ok()?;
        return Some(format!(
            "{};2;{};{};{}",
            base + 8,
            rgb >> 16,
            (rgb >> 8) & 255,
            rgb & 255
        ));
    }
    let (bright, name) = value.strip_prefix("bright").map_or((0, value), |v| (8, v));
    let index = match name {
        "black" => 0,
        "red" => 1,
        "green" => 2,
        "yellow" => 3,
        "blue" => 4,
        "magenta" => 5,
        "cyan" => 6,
        "white" => 7,
        "default" if bright == 0 => return Some((base + 9).to_string()),
        v if bright == 0 => v.parse::<u8>().ok()? as usize,
        _ => return None,
    } + bright;
    Some(match index {
        0..=7 => (base + index).to_string(),
        8..=15 => (base + 60 + index - 8).to_string(),
        _ => format!("{};5;{index}", base + 8),
    })
}

pub(super) fn parse(value: &str) -> Result<String, Fail> {
    let mut attrs = BTreeSet::new();
    let mut colors = Vec::new();
    let mut reset = false;
    let invalid = || Fail::Code(255, format!("error: invalid color value: {value}"));
    for word in value.to_ascii_lowercase().split_ascii_whitespace() {
        if word == "reset" {
            reset = true;
            continue;
        }
        let (name, off) = word
            .strip_prefix("no")
            .map_or((word, false), |s| (s.strip_prefix('-').unwrap_or(s), true));
        let (on_code, off_code) = match name {
            "bold" => (1, 22),
            "dim" => (2, 22),
            "italic" => (3, 23),
            "ul" => (4, 24),
            "blink" => (5, 25),
            "reverse" => (7, 27),
            "strike" => (9, 29),
            _ => {
                if colors.len() == 2 {
                    return Err(invalid());
                }
                colors.push(channel(word, !colors.is_empty()).ok_or_else(invalid)?);
                continue;
            }
        };
        attrs.insert(if off { off_code } else { on_code });
    }
    let mut codes = Vec::new();
    if reset {
        codes.push(String::new());
    }
    codes.extend(attrs.into_iter().map(|n| n.to_string()));
    codes.extend(colors.into_iter().filter(|s| !s.is_empty()));
    Ok(if codes.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", codes.join(";"))
    })
}

/// Precompute escapes once per invocation. A disabled palette never touches
/// file bytes and needs no per-line allocations.
#[derive(Default)]
pub(super) struct Palette {
    slots: BTreeMap<&'static str, String>,
}

impl Palette {
    pub fn new(
        cfg: &Config,
        group: &str,
        on: bool,
        defaults: &[(&'static str, &str)],
    ) -> Result<Self, Fail> {
        let mut slots = BTreeMap::new();
        if on {
            for &(name, default) in defaults {
                let mut setting = cfg.get("color", Some(group), name);
                if group == "grep" && matches!(name, "matchSelected" | "matchContext") {
                    setting = setting.or_else(|| cfg.get("color", Some(group), "match"));
                }
                slots.insert(name, parse(setting.unwrap_or(default))?);
            }
        }
        Ok(Self { slots })
    }
    pub fn active(&self) -> bool {
        !self.slots.is_empty()
    }
    pub fn code(&self, name: &str) -> &str {
        self.slots.get(name).map_or("", String::as_str)
    }
    pub fn write(
        &self,
        out: &mut (impl Write + ?Sized),
        slot: &str,
        bytes: &[u8],
    ) -> std::io::Result<()> {
        let code = self.code(slot);
        if code.is_empty() || bytes.is_empty() {
            return out.write_all(bytes);
        }
        out.write_all(code.as_bytes())?;
        out.write_all(bytes)?;
        out.write_all(RESET.as_bytes())
    }
    pub fn paint(&self, slot: &str, text: &str) -> String {
        let code = self.code(slot);
        if code.is_empty() {
            text.into()
        } else {
            format!("{code}{text}{RESET}")
        }
    }
}
