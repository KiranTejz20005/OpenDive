//! Task store: active / queued / done tasks and notes, kept in a small JSON
//! file next to the config (the Mac version uses SQLite; a list this size
//! does not need a database).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: u64,
    pub title: String,
    /// active | queued | done
    pub status: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TaskStore {
    pub tasks: Vec<Task>,
    pub notes: Vec<(Option<u64>, String)>,
    next: u64,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl TaskStore {
    pub fn memory() -> Self {
        TaskStore {
            next: 1,
            ..Default::default()
        }
    }

    pub fn open(path: PathBuf) -> Self {
        let mut s: TaskStore = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        s.next = s
            .next
            .max(s.tasks.iter().map(|t| t.id).max().unwrap_or(0) + 1);
        s.path = Some(path);
        s
    }

    fn save(&self) {
        if let Some(p) = &self.path {
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            if let Ok(t) = serde_json::to_string_pretty(self) {
                let _ = std::fs::write(p, t);
            }
        }
    }

    fn deactivate(&mut self) {
        for t in self.tasks.iter_mut().filter(|t| t.status == "active") {
            t.status = "queued".into();
        }
    }

    pub fn add(&mut self, title: &str, activate: bool) -> Task {
        let status = if activate || self.active().is_none() {
            self.deactivate();
            "active"
        } else {
            "queued"
        };
        let t = Task {
            id: self.next,
            title: title.into(),
            status: status.into(),
        };
        self.next += 1;
        self.tasks.push(t.clone());
        self.save();
        t
    }

    pub fn activate(&mut self, id: u64) -> bool {
        if !self.tasks.iter().any(|t| t.id == id) {
            return false;
        }
        self.deactivate();
        if let Some(t) = self.tasks.iter_mut().find(|t| t.id == id) {
            t.status = "active".into();
        }
        self.save();
        true
    }

    pub fn done(&mut self, id: u64) -> bool {
        let found = self
            .tasks
            .iter_mut()
            .find(|t| t.id == id)
            .map(|t| t.status = "done".into())
            .is_some();
        self.save();
        found
    }

    pub fn active(&self) -> Option<&Task> {
        self.tasks.iter().rev().find(|t| t.status == "active")
    }

    pub fn note(&mut self, text: &str) {
        let id = self.active().map(|t| t.id);
        self.notes.push((id, text.into()));
        if self.notes.len() > 200 {
            self.notes.remove(0);
        }
        self.save();
    }

    /// Notes of the active task (or loose notes).
    pub fn notes_for_active(&self) -> Vec<String> {
        let id = self.active().map(|t| t.id);
        self.notes
            .iter()
            .filter(|(t, _)| *t == id || t.is_none())
            .map(|(_, n)| n.clone())
            .collect()
    }

    /// `#1 [active] title` lines for the prompt; open tasks only, newest last.
    pub fn summary(&self) -> String {
        let open: Vec<String> = self
            .tasks
            .iter()
            .filter(|t| t.status != "done")
            .map(|t| format!("#{} [{}] {}", t.id, t.status, t.title))
            .collect();
        if open.is_empty() {
            "none".into()
        } else {
            open[open.len().saturating_sub(8)..].join("\n")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store() {
        let mut s = TaskStore::memory();
        let a = s.add("one", false);
        assert_eq!(a.status, "active");
        let b = s.add("two", false);
        assert_eq!(b.status, "queued");
        assert!(s.activate(b.id));
        assert_eq!(s.active().unwrap().id, b.id);
        s.note("remember");
        assert_eq!(s.notes_for_active(), vec!["remember".to_string()]);
        assert!(s.done(a.id));
        assert!(!s.done(99));
        assert_eq!(s.summary(), "#2 [active] two");
    }
}
