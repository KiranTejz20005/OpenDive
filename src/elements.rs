//! Accessibility element tables: the target app's UI Automation elements,
//! numbered, so the planner can write `press #12` instead of guessing pixels.
//!
//! Privacy: the table holds only elements of the app in front, never a
//! password field or anything under one, and only elements whose centre is on
//! the frame the model sees.

use std::collections::BTreeMap;

pub const MAX_ELEMENTS: usize = 150;
pub const PROMPT_VALUE_CHARS: usize = 60;
pub const MAX_TEXT: usize = 200;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Element {
    /// button, field, link, tab, menuitem, checkbox, radio, combobox, row, ...
    pub role: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub placeholder: Option<String>,
    pub id: Option<String>,
    pub value: Option<String>,
    pub enabled: bool,
    /// Rect in the frame's pixels.
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// Index into the backend's list of live elements (not shown to the model).
    pub handle: usize,
}

impl Element {
    /// The visible name: title, label, placeholder, then id.
    pub fn name(&self) -> String {
        for v in [&self.title, &self.label, &self.placeholder, &self.id]
            .into_iter()
            .flatten()
        {
            if !v.trim().is_empty() {
                return v.trim().to_string();
            }
        }
        String::new()
    }

    pub fn center(&self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
}

/// One printable line of text, capped; None when empty.
pub fn clean_text(v: &str) -> Option<String> {
    let s: String = v
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let s: String = s.chars().take(MAX_TEXT).collect();
    (!s.is_empty()).then_some(s)
}

#[derive(Debug, Clone, Default)]
pub struct ElementTable {
    /// Id of this read; element commands are valid for it only.
    pub table: String,
    pub width: u32,
    pub height: u32,
    pub elements: BTreeMap<u32, Element>,
    pub truncated: bool,
}

impl ElementTable {
    /// Number the elements 1..N, keep those whose centre is on the frame,
    /// enabled ones first, capped at MAX_ELEMENTS.
    pub fn build(table: String, width: u32, height: u32, mut els: Vec<Element>) -> Self {
        els.retain(|e| {
            let (cx, cy) = e.center();
            e.w > 0 && e.h > 0 && cx >= 0 && cy >= 0 && (cx as u32) < width && (cy as u32) < height
        });
        els.sort_by_key(|e| !e.enabled); // stable: keeps reading order
        let truncated = els.len() > MAX_ELEMENTS;
        let elements = els
            .into_iter()
            .take(MAX_ELEMENTS)
            .enumerate()
            .map(|(i, e)| (i as u32 + 1, e))
            .collect();
        ElementTable {
            table,
            width,
            height,
            elements,
            truncated,
        }
    }

    pub fn get(&self, n: u32) -> Option<&Element> {
        self.elements.get(&n)
    }

    pub fn len(&self) -> usize {
        self.elements.len()
    }

    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }

    /// Prompt lines: `#2 button "Search" @734,144`, the centre in the space
    /// the model writes (pixels or the 0-1000 grid).
    pub fn lines(&self, grid: bool) -> Vec<String> {
        let mut out = Vec::new();
        for (n, el) in &self.elements {
            let (mut cx, mut cy) = el.center();
            if grid {
                cx = (cx as f64 * 1000.0 / self.width.max(1) as f64).round() as i32;
                cy = (cy as f64 * 1000.0 / self.height.max(1) as f64).round() as i32;
            }
            let name = el.name();
            let mut line = format!("#{n} {}", el.role);
            if !name.is_empty() {
                line += &format!(
                    " {}",
                    crate::commands::quote(
                        &name.chars().take(PROMPT_VALUE_CHARS).collect::<String>()
                    )
                );
            }
            if let Some(v) = &el.value
                && !v.is_empty()
                && *v != name
            {
                line += &format!(
                    " = {}",
                    crate::commands::quote(&v.chars().take(PROMPT_VALUE_CHARS).collect::<String>())
                );
            }
            if !el.enabled {
                line += " (disabled)";
            }
            out.push(format!("{line} @{cx},{cy}"));
        }
        out
    }

    /// Names and values, for a decision question about the app state.
    pub fn state_text(&self, limit: usize) -> String {
        let mut parts = Vec::new();
        for el in self.elements.values().take(limit) {
            let name = el.name();
            if name.is_empty() && el.value.is_none() {
                continue;
            }
            let mut s = if name.is_empty() {
                el.role.clone()
            } else {
                format!(
                    "{} {}",
                    el.role,
                    crate::commands::quote(&name.chars().take(40).collect::<String>())
                )
            };
            if let Some(v) = &el.value
                && *v != name
            {
                s += &format!(
                    " = {}",
                    crate::commands::quote(&v.chars().take(PROMPT_VALUE_CHARS).collect::<String>())
                );
            }
            parts.push(s);
        }
        parts.join("; ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(role: &str, name: &str, x: i32, y: i32, enabled: bool) -> Element {
        Element {
            role: role.into(),
            title: Some(name.into()),
            enabled,
            x,
            y,
            w: 20,
            h: 10,
            ..Default::default()
        }
    }

    #[test]
    fn builds_numbers_and_lines() {
        let t = ElementTable::build(
            "t1".into(),
            200,
            100,
            vec![
                el("button", "Off", 0, 0, false),
                el("button", "OK", 10, 10, true),
                el("link", "Away", 500, 10, true),
            ],
        );
        assert_eq!(t.len(), 2, "off-frame element dropped");
        assert_eq!(t.get(1).unwrap().name(), "OK", "enabled first");
        assert_eq!(
            t.lines(false),
            vec![
                "#1 button \"OK\" @20,15",
                "#2 button \"Off\" (disabled) @10,5"
            ]
        );
        assert_eq!(t.lines(true)[0], "#1 button \"OK\" @100,150");
        assert!(t.state_text(10).contains("button \"OK\""));
        assert_eq!(clean_text("  a\n\tb  ").as_deref(), Some("a b"));
        assert_eq!(clean_text("   "), None);
    }
}
