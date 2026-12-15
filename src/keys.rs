//! Key names and Windows virtual-key codes.
//!
//! The command grammar uses portable key names (`cmd`, `option`,
//! `control`, `return`, ...) so prompts and logs read the same on every OS.
//! On Windows `cmd` is the Windows key, `option` is Alt and `delete` is the
//! Delete key (forward delete); Backspace stays `backspace`.
//!
//! Pure: no Win32 calls, so it is tested on any OS.

/// Canonical key names. Order does not matter.
pub const KEYS: &[&str] = &[
    // letters and digits
    "a",
    "b",
    "c",
    "d",
    "e",
    "f",
    "g",
    "h",
    "i",
    "j",
    "k",
    "l",
    "m",
    "n",
    "o",
    "p",
    "q",
    "r",
    "s",
    "t",
    "u",
    "v",
    "w",
    "x",
    "y",
    "z",
    "0",
    "1",
    "2",
    "3",
    "4",
    "5",
    "6",
    "7",
    "8",
    "9",
    // punctuation
    "=",
    "+",
    "-",
    "]",
    "[",
    "'",
    ";",
    "\\",
    ",",
    "/",
    ".",
    "`",
    // named
    "return",
    "tab",
    "space",
    "backspace",
    "escape",
    "forwarddelete",
    "home",
    "end",
    "pageup",
    "pagedown",
    "left",
    "right",
    "down",
    "up",
    "help",
    "capslock",
    "insert",
    "printscreen",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
    "volumeup",
    "volumedown",
    "mute",
    "apps",
    // modifiers
    "cmd",
    "shift",
    "option",
    "control",
    "rightcmd",
    "rightshift",
    "rightoption",
    "rightcontrol",
];

pub const MODIFIERS: &[&str] = &[
    "cmd",
    "shift",
    "option",
    "control",
    "rightcmd",
    "rightshift",
    "rightoption",
    "rightcontrol",
];

const ALIASES: &[(&str, &str)] = &[
    ("command", "cmd"),
    ("meta", "cmd"),
    ("super", "cmd"),
    ("win", "cmd"),
    ("windows", "cmd"),
    ("⌘", "cmd"),
    ("rightwin", "rightcmd"),
    ("rightalt", "rightoption"),
    ("rightctrl", "rightcontrol"),
    ("alt", "option"),
    ("opt", "option"),
    ("⌥", "option"),
    ("ctrl", "control"),
    ("ctl", "control"),
    ("⌃", "control"),
    ("⇧", "shift"),
    ("enter", "return"),
    ("ret", "return"),
    ("↩", "return"),
    ("esc", "escape"),
    ("bksp", "backspace"),
    ("back", "backspace"),
    // On Windows the key labelled Delete deletes forward.
    ("delete", "forwarddelete"),
    ("del", "forwarddelete"),
    ("ins", "insert"),
    ("prtsc", "printscreen"),
    ("pgup", "pageup"),
    ("pgdn", "pagedown"),
    ("page_up", "pageup"),
    ("page_down", "pagedown"),
    ("arrowleft", "left"),
    ("arrowright", "right"),
    ("arrowup", "up"),
    ("arrowdown", "down"),
    ("spacebar", "space"),
    ("minus", "-"),
    ("equal", "="),
    ("equals", "="),
    ("comma", ","),
    ("period", "."),
    ("slash", "/"),
    ("backslash", "\\"),
    ("semicolon", ";"),
    ("quote", "'"),
    ("backtick", "`"),
    ("grave", "`"),
    ("plus", "+"),
    ("menu", "apps"),
];

/// The canonical name of `name`, or None when unknown.
pub fn normalize_key(name: &str) -> Option<String> {
    let k = name.trim().to_lowercase();
    if k.is_empty() {
        return None;
    }
    if KEYS.contains(&k.as_str()) {
        return Some(k);
    }
    let k = ALIASES
        .iter()
        .find(|(a, _)| *a == k)
        .map(|(_, c)| c.to_string())
        .unwrap_or(k);
    KEYS.contains(&k.as_str()).then_some(k)
}

pub fn is_modifier(key: &str) -> bool {
    MODIFIERS.contains(&key)
}

/// `"ctrl+shift+t"` -> `["control", "shift", "t"]`; None when any key is unknown.
pub fn parse_combo(combo: &str) -> Option<Vec<String>> {
    let text: String = combo
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if text == "+" || text.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = text.split('+').collect();
    // "ctrl++" means ctrl and "+".
    let mut plus = false;
    if text.ends_with("++") && parts.len() >= 2 && parts[parts.len() - 1].is_empty() {
        parts.truncate(parts.len() - 2);
        plus = true;
    }
    let mut keys = Vec::new();
    for p in parts {
        if p.is_empty() {
            return None;
        }
        keys.push(normalize_key(p)?);
    }
    if plus {
        keys.push("+".into());
    }
    (!keys.is_empty()).then_some(keys)
}

/// Windows virtual-key code for a canonical key. Punctuation uses the US
/// layout's OEM codes; the Windows backend first asks the active layout
/// (VkKeyScanW) and uses these only as the fallback.
pub fn virtual_key(key: &str) -> Option<u16> {
    let vk = match key {
        "backspace" => 0x08,
        "tab" => 0x09,
        "return" => 0x0D,
        "capslock" => 0x14,
        "escape" => 0x1B,
        "space" => 0x20,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "end" => 0x23,
        "home" => 0x24,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "printscreen" => 0x2C,
        "insert" => 0x2D,
        "forwarddelete" => 0x2E,
        "help" => 0x2F,
        "cmd" => 0x5B,
        "rightcmd" => 0x5C,
        "apps" => 0x5D,
        "shift" => 0xA0,
        "rightshift" => 0xA1,
        "control" => 0xA2,
        "rightcontrol" => 0xA3,
        "option" => 0xA4,
        "rightoption" => 0xA5,
        "mute" => 0xAD,
        "volumedown" => 0xAE,
        "volumeup" => 0xAF,
        ";" => 0xBA,
        "=" | "+" => 0xBB,
        "," => 0xBC,
        "-" => 0xBD,
        "." => 0xBE,
        "/" => 0xBF,
        "`" => 0xC0,
        "[" => 0xDB,
        "\\" => 0xDC,
        "]" => 0xDD,
        "'" => 0xDE,
        k if k.len() >= 2
            && k.starts_with('f')
            && k[1..].parse::<u16>().is_ok_and(|n| (1..=12).contains(&n)) =>
        {
            0x70 + k[1..].parse::<u16>().unwrap() - 1
        }
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => {
            k.as_bytes()[0].to_ascii_uppercase() as u16
        }
        _ => return None,
    };
    Some(vk)
}

/// Keys SendInput must flag as extended.
pub fn is_extended(key: &str) -> bool {
    matches!(
        key,
        "pageup"
            | "pagedown"
            | "end"
            | "home"
            | "left"
            | "up"
            | "right"
            | "down"
            | "insert"
            | "forwarddelete"
            | "cmd"
            | "rightcmd"
            | "apps"
            | "rightcontrol"
            | "rightoption"
            | "mute"
            | "volumedown"
            | "volumeup"
            | "printscreen"
    )
}

/// A key without its left/right side: `rightshift` -> `shift`.
pub fn sideless(key: &str) -> &str {
    match key {
        "rightcmd" => "cmd",
        "rightshift" => "shift",
        "rightoption" => "option",
        "rightcontrol" => "control",
        k => k,
    }
}

/// SendInput's 0..65535 absolute space over the virtual desktop
/// (`origin`, `size`), aiming inside the target pixel.
pub fn absolute(pixel: i32, origin: i32, size: i32) -> Option<i32> {
    let p = pixel as i64 - origin as i64;
    if !(0 < size && size <= 65536 && 0 <= p && p < size as i64) {
        return None;
    }
    Some((((p as f64 + 0.5) * 65536.0 / size as f64) - 0.5).ceil() as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_aliases_and_combos() {
        assert_eq!(normalize_key("Ctrl").as_deref(), Some("control"));
        assert_eq!(normalize_key("win").as_deref(), Some("cmd"));
        assert_eq!(normalize_key("Delete").as_deref(), Some("forwarddelete"));
        assert_eq!(normalize_key("backspace").as_deref(), Some("backspace"));
        assert_eq!(normalize_key("hyper"), None);
        assert_eq!(
            parse_combo("ctrl+shift+t").unwrap(),
            vec!["control", "shift", "t"]
        );
        assert_eq!(parse_combo("ctrl++").unwrap(), vec!["control", "+"]);
        assert_eq!(parse_combo("ctrl+"), None);
        assert_eq!(parse_combo("+"), None);
        assert_eq!(parse_combo("alt + f4").unwrap(), vec!["option", "f4"]);
    }

    #[test]
    fn virtual_keys() {
        assert_eq!(virtual_key("return"), Some(0x0D));
        assert_eq!(virtual_key("cmd"), Some(0x5B));
        assert_eq!(virtual_key("a"), Some(0x41));
        assert_eq!(virtual_key("7"), Some(0x37));
        assert_eq!(virtual_key("f12"), Some(0x7B));
        assert_eq!(virtual_key(";"), Some(0xBA));
        assert_eq!(virtual_key("f13"), None);
        for k in KEYS {
            assert!(virtual_key(k).is_some(), "{k}");
        }
        assert!(is_extended("left") && !is_extended("a"));
    }

    #[test]
    fn absolute_mapping() {
        assert_eq!(absolute(0, 0, 1920), Some(17));
        assert_eq!(absolute(1919, 0, 1920), Some(65519));
        assert_eq!(absolute(-1920, -1920, 3840), Some(9));
        assert_eq!(absolute(1920, 0, 1920), None);
        assert_eq!(absolute(-1, 0, 1920), None);
    }
}
