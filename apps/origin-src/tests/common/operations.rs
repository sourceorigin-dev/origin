//! Apply operation plans in CLI tests and benchmarks.

use std::fs;

use super::common::Repo;

impl Repo {
    pub fn apply_operations(&self, operations: serde_json::Value) {
        let mut plan: serde_json::Value =
            serde_json::from_str(&self.ok(&["operations"])).expect("plan");
        plan["operations"] = operations;
        let file = self.config().join("plan.json");
        fs::write(&file, plan.to_string()).expect("write plan");
        self.ok(&["apply", file.to_str().expect("path")]);
    }
}
