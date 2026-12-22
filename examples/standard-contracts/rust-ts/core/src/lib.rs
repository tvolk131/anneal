//! Task-board core: the command and event types a TypeScript UI exchanges
//! with this Rust backend, and the backend logic that implements them.
//!
//! Only the `#[derive(TS)]` types form the contract. `TaskBoard` is internal:
//! editing it rebuilds the exporter, but the emitted TypeScript is unchanged,
//! so TypeScript consumers stay cached.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low,
    Normal,
    Urgent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: u32,
    pub title: String,
    pub priority: Priority,
    pub done: bool,
    pub tags: Vec<String>,
    pub due_date: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Command {
    AddTask { title: String, priority: Priority, tags: Vec<String> },
    Complete { id: u32 },
    Rename { id: u32, title: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Event {
    TaskAdded { task: Task },
    TaskUpdated { task: Task },
    Rejected { reason: String },
}

/// The TypeScript contract, one exported declaration per type.
pub fn typescript_contract() -> String {
    let cfg = ts_rs::Config::default();
    let decls = [
        Priority::decl(&cfg),
        Task::decl(&cfg),
        Command::decl(&cfg),
        Event::decl(&cfg),
    ];
    let mut out = String::from("// Generated from tasks-core by ts-rs. Do not edit.\n");
    for decl in decls {
        out.push_str("\nexport ");
        out.push_str(decl.trim());
        out.push('\n');
    }
    out
}

/// In-memory implementation of the commands.
#[derive(Default)]
pub struct TaskBoard {
    tasks: Vec<Task>,
}

impl TaskBoard {
    pub fn apply(&mut self, command: Command) -> Event {
        match command {
            Command::AddTask { title, priority, tags } => {
                let title = title.trim().to_owned();
                if title.is_empty() {
                    return Event::Rejected { reason: "title must not be empty".into() };
                }
                let task = Task {
                    id: self.tasks.len() as u32 + 1,
                    title,
                    priority,
                    done: false,
                    tags,
                    due_date: None,
                };
                self.tasks.push(task.clone());
                Event::TaskAdded { task }
            }
            Command::Complete { id } => self.update(id, |t| t.done = true),
            Command::Rename { id, title } => self.update(id, |t| t.title = title),
        }
    }

    fn update(&mut self, id: u32, change: impl FnOnce(&mut Task)) -> Event {
        match self.tasks.iter_mut().find(|t| t.id == id) {
            Some(task) => {
                change(task);
                Event::TaskUpdated { task: task.clone() }
            }
            None => Event::Rejected { reason: format!("no task {id}") },
        }
    }

    pub fn open_count(&self) -> usize {
        self.tasks.iter().filter(|t| !t.done).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_then_complete() {
        let mut board = TaskBoard::default();
        let added = board.apply(Command::AddTask { title: " Ship ".into(), priority: Priority::Urgent, tags: vec![] });
        assert!(matches!(added, Event::TaskAdded { ref task } if task.title == "Ship"));
        assert_eq!(board.open_count(), 1);
        assert!(matches!(board.apply(Command::Complete { id: 1 }), Event::TaskUpdated { .. }));
        assert_eq!(board.open_count(), 0);
    }

    #[test]
    fn rejects_unknown_ids_and_empty_titles() {
        let mut board = TaskBoard::default();
        assert!(matches!(board.apply(Command::Complete { id: 9 }), Event::Rejected { .. }));
        let empty = Command::AddTask { title: "  ".into(), priority: Priority::Low, tags: vec![] };
        assert!(matches!(board.apply(empty), Event::Rejected { .. }));
    }

    #[test]
    fn contract_exports_every_type() {
        let ts = typescript_contract();
        for name in ["Priority", "Task", "Command", "Event"] {
            assert!(ts.contains(&format!("export type {name} =")), "missing {name}:\n{ts}");
        }
        assert!(ts.contains("dueDate: string | null"), "{ts}");
    }
}
