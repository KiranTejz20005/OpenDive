//! A saved routine: the request, the target app, and up to 40 portable steps.
//!
//! Steps name a control (`press` / `focus` / `type` / `plan`) or are a bare
//! `plan`. Coordinates, key sequences, and typed characters are never stored.
//! A `type` step is only a search field, and it stores the 1-based index of a
//! word in the user's request.

use serde::Serialize;

use crate::config::redact;

const MAX_STEPS: usize = 40;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Step {
    pub action: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub role: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub word: Option<u32>,
}

impl Step {
    fn plan() -> Self {
        Step {
            action: "plan".into(),
            role: String::new(),
            label: String::new(),
            word: None,
        }
    }

    fn named(action: &str, role: &str, label: &str, word: Option<u32>) -> Self {
        Step {
            action: action.into(),
            role: role.into(),
            label: label.into(),
            word,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Routine {
    pub request: String,
    pub target: String,
    pub steps: Vec<Step>,
}

pub struct Recording {
    request: String,
    target: String,
    steps: Vec<Step>,
    eligible: bool,
}

impl Recording {
    pub fn new(request: &str, target: &str) -> Self {
        let request = request.to_string();
        let target = target.to_string();
        let eligible = public_line(&request, 512) && public_line(&target, 256);
        Recording {
            request,
            target,
            steps: Vec::new(),
            eligible,
        }
    }

    /// `verb` is the command word (`press`, `click`, `type`, …). `role` and
    /// `label` are set for an element command. `role` `"disabled"` means the
    /// control was disabled. `typed` is the text of a type command; it is not
    /// stored.
    pub fn acknowledge(
        &mut self,
        verb: &str,
        role: Option<&str>,
        label: Option<&str>,
        typed: Option<&str>,
    ) {
        if !self.eligible {
            return;
        }
        let verb = verb.strip_prefix("el_").unwrap_or(verb);
        if !mutating(verb) {
            return;
        }
        if self.steps.len() >= MAX_STEPS {
            self.eligible = false;
            return;
        }
        if blocked_target(role, label) {
            self.eligible = false;
            return;
        }
        if verb == "type" {
            self.note_type(role, label, typed);
            return;
        }
        let Some(role) = role.filter(|r| !r.is_empty()) else {
            self.steps.push(Step::plan());
            return;
        };
        let Some(label) = label.filter(|l| !l.is_empty()) else {
            self.steps.push(Step::plan());
            return;
        };
        if !public_line(label, 200) {
            self.eligible = false;
            return;
        }
        if !actionable(role) {
            self.steps.push(Step::plan());
            return;
        }
        let action = match verb {
            "press" | "focus" => verb,
            "click" => "press",
            _ => "plan",
        };
        self.steps.push(Step::named(action, role, label, None));
    }

    pub fn candidate(&self, status: &str) -> Option<Routine> {
        if status != "done"
            || !self.eligible
            || self.steps.is_empty()
            || self.steps.len() > MAX_STEPS
        {
            return None;
        }
        if !public_line(&self.request, 512) || !public_line(&self.target, 256) {
            return None;
        }
        if self
            .steps
            .iter()
            .any(|s| !s.role.is_empty() && !public_line(&s.label, 200))
        {
            return None;
        }
        Some(Routine {
            request: self.request.clone(),
            target: self.target.clone(),
            steps: self.steps.clone(),
        })
    }

    fn note_type(&mut self, role: Option<&str>, label: Option<&str>, typed: Option<&str>) {
        // Typing with no element is unknown focus. Anywhere but a search
        // field, or text the user did not say, drops the whole recording.
        let (Some(role), Some(label)) = (role, label) else {
            self.eligible = false;
            return;
        };
        if !search_field(role, label) || !public_line(label, 200) {
            self.eligible = false;
            return;
        }
        let Some(word) = typed.and_then(|text| word_index(&self.request, text)) else {
            self.eligible = false;
            return;
        };
        self.steps
            .push(Step::named("type", role, label, Some(word)));
    }
}

fn mutating(verb: &str) -> bool {
    matches!(
        verb,
        "click" | "double" | "drag" | "type" | "press" | "hold" | "scroll" | "open" | "focus"
    )
}

fn blocked_target(role: Option<&str>, label: Option<&str>) -> bool {
    let role = role.unwrap_or("");
    let label = label.unwrap_or("");
    let role = role.to_ascii_lowercase();
    let role = role.strip_prefix("ax").unwrap_or(&role);
    role == "disabled"
        || role == "dialog"
        || role == "alert"
        || role == "sheet"
        || role.contains("dialog")
        || label.to_ascii_lowercase().contains("(disabled)")
}

fn actionable(role: &str) -> bool {
    let role = role.to_ascii_lowercase();
    let role = role.strip_prefix("ax").unwrap_or(&role);
    matches!(
        role,
        "button"
            | "checkbox"
            | "radiobutton"
            | "radio"
            | "menuitem"
            | "menubutton"
            | "popupbutton"
            | "link"
            | "disclosuretriangle"
            | "tab"
            | "textfield"
            | "field"
            | "textarea"
            | "searchfield"
            | "search"
            | "combobox"
            | "cell"
            | "row"
            | "slider"
            | "incrementor"
            | "colorwell"
            | "edit"
    )
}

fn search_field(role: &str, label: &str) -> bool {
    let role_l = role.to_ascii_lowercase();
    let label_l = label.to_ascii_lowercase();
    if role_l.contains("secure")
        || role_l.contains("password")
        || label_l.contains("password")
        || label_l.contains("secret")
    {
        return false;
    }
    let bare = role_l.strip_prefix("ax").unwrap_or(&role_l);
    let search_role = bare.contains("search");
    let text = search_role || matches!(bare, "field" | "textfield" | "textarea" | "edit");
    text && (search_role || label_l.contains("search"))
}

/// 1-based index of `typed` among the request's words, when it is one plain word.
fn word_index(request: &str, typed: &str) -> Option<u32> {
    let words: Vec<&str> = request.split_whitespace().collect();
    let i = words.iter().position(|w| *w == typed)?;
    let word = words[i];
    if word.chars().count() > 40 || !word.chars().all(|c| c.is_alphabetic()) || redact(word) != word
    {
        return None;
    }
    Some(i as u32 + 1)
}

fn public_line(value: &str, limit: usize) -> bool {
    let n = value.chars().count();
    n > 0
        && n <= limit
        && value.chars().any(|c| !c.is_whitespace())
        && value.chars().all(|c| !c.is_control())
        && redact(value) == value
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn press_on_a_named_button_records() {
        let mut rec = Recording::new("save the document", "Notepad");
        rec.acknowledge("press", Some("button"), Some("Save"), None);
        let v = serde_json::to_value(rec.candidate("done").unwrap()).unwrap();
        assert_eq!(v["request"], "save the document");
        assert_eq!(v["target"], "Notepad");
        assert_eq!(
            v["steps"],
            json!([{"action": "press", "role": "button", "label": "Save"}])
        );
        assert!(v["steps"][0].get("word").is_none());
    }

    #[test]
    fn type_into_a_search_field_stores_a_word_index() {
        let mut rec = Recording::new("search for Jev", "Browser");
        rec.acknowledge("type", Some("field"), Some("Search"), Some("Jev"));
        let v = serde_json::to_value(rec.candidate("done").unwrap()).unwrap();
        assert_eq!(
            v["steps"],
            json!([{
                "action": "type",
                "role": "field",
                "label": "Search",
                "word": 3
            }])
        );
        let encoded = v.to_string();
        assert_eq!(encoded.matches("Jev").count(), 1);
        assert!(!encoded.contains("\"text\""));
    }

    #[test]
    fn type_outside_the_request_is_not_saved() {
        let mut rec = Recording::new("search for Jev", "Browser");
        rec.acknowledge("press", Some("button"), Some("Search"), None);
        rec.acknowledge("type", Some("field"), Some("Search"), Some("unrequested"));
        assert!(rec.candidate("done").is_none());
    }

    #[test]
    fn candidate_requires_done() {
        let mut rec = Recording::new("save the document", "Notepad");
        rec.acknowledge("press", Some("button"), Some("Save"), None);
        for status in [
            "asked",
            "stopped",
            "error",
            "timeout",
            "unverified",
            "max_turns",
        ] {
            assert!(rec.candidate(status).is_none(), "{status}");
        }
        assert!(rec.candidate("done").is_some());
        assert!(
            Recording::new("save the document", "Notepad")
                .candidate("done")
                .is_none()
        );
    }

    #[test]
    fn secret_request_is_not_saved() {
        let mut rec = Recording::new("paste the key sk-abcdefghijklmnopqrstuvwxyz", "Notepad");
        rec.acknowledge("press", Some("button"), Some("OK"), None);
        assert!(rec.candidate("done").is_none());
    }

    #[test]
    fn click_and_keys_are_a_bare_plan() {
        let mut rec = Recording::new("save the document", "Notepad");
        rec.acknowledge("click", None, None, None);
        rec.acknowledge("press", None, None, None);
        let v = serde_json::to_value(rec.candidate("done").unwrap()).unwrap();
        assert_eq!(v["steps"], json!([{"action": "plan"}, {"action": "plan"}]));
        let encoded = v["steps"].to_string();
        assert!(!encoded.contains("100"));
        assert!(!encoded.contains("ctrl"));
    }

    #[test]
    fn unknown_focus_dialog_and_overflow_are_not_saved() {
        let mut typed = Recording::new("search for Jev", "Browser");
        typed.acknowledge("type", None, None, Some("Jev"));
        assert!(typed.candidate("done").is_none());

        let mut dialog = Recording::new("save the document", "Notepad");
        dialog.acknowledge("press", Some("dialog"), Some("Save"), None);
        assert!(dialog.candidate("done").is_none());

        let mut disabled = Recording::new("save the document", "Notepad");
        disabled.acknowledge("press", Some("disabled"), Some("Save"), None);
        assert!(disabled.candidate("done").is_none());

        let mut rec = Recording::new("save the document", "Notepad");
        for _ in 0..MAX_STEPS {
            rec.acknowledge("press", Some("button"), Some("Save"), None);
        }
        assert!(rec.candidate("done").is_some());
        rec.acknowledge("press", Some("button"), Some("Save"), None);
        assert!(rec.candidate("done").is_none());
    }
}
