//! Apply operation plans in CLI tests and benchmarks.

use std::fs;
use std::path::Path;

use super::common::Repo;

impl Repo {
    pub fn apply_operations(&self, operations: serde_json::Value) {
        self.apply_operations_in(self.root(), operations);
    }

    pub fn apply_operations_in(&self, cwd: &Path, operations: serde_json::Value) {
        let mut plan: serde_json::Value =
            serde_json::from_str(&self.ok_in(cwd, &["operations"])).expect("plan");
        plan["operations"] = operations;
        let file = self.config().join("plan.json");
        fs::write(&file, plan.to_string()).expect("write plan");
        self.ok_in(cwd, &["apply", file.to_str().expect("path")]);
    }

    pub fn move_second_line(&self, from: &str, to: &str, before: usize) {
        self.move_line_in(self.root(), from, 2, to, before);
    }

    pub fn move_line_in(&self, cwd: &Path, from: &str, line: usize, to: &str, before: usize) {
        self.apply_operations_in(
            cwd,
            serde_json::json!([
                {"op":"move","from":from,"range":{"start":line,"count":1},"to":to,"before":before}
            ]),
        );
    }

    pub fn replace_second_line_with_move(&self, from: &str, to: &str) {
        self.apply_operations(serde_json::json!([
            {"op":"move","from":from,"range":{"start":2,"count":1},"to":to,"before":2},
            {"op":"replace","path":to,"range":{"start":3,"count":1},"text":""}
        ]));
    }
}
