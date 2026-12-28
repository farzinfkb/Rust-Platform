//! What an application calls its runs, without I/O.

use serde::Serialize;

/// The names of tasks and outcomes in an application, and what some of the outcomes mean.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunCatalog {
    tasks: Vec<&'static str>,
    outcomes: Vec<&'static str>,
    failed: Option<&'static str>,
    handed_over: Option<&'static str>,
}

impl RunCatalog {
    /// With every task and every outcome.
    #[must_use]
    pub fn new(tasks: &[&'static str], outcomes: &[&'static str]) -> Self {
        Self {
            tasks: tasks.to_vec(),
            outcomes: outcomes.to_vec(),
            failed: None,
            handed_over: None,
        }
    }

    /// The outcome of a run that failed.
    #[must_use]
    pub fn failed(mut self, outcome: &'static str) -> Self {
        self.failed = Some(self.known(outcome));
        self
    }

    /// The outcome of a run that left the answer to a person. A report counts its reasons.
    #[must_use]
    pub fn handed_over(mut self, outcome: &'static str) -> Self {
        self.handed_over = Some(self.known(outcome));
        self
    }

    fn known(&mut self, outcome: &'static str) -> &'static str {
        if !self.outcomes.contains(&outcome) {
            self.outcomes.push(outcome);
        }
        outcome
    }

    /// Every outcome.
    #[must_use]
    pub fn outcomes(&self) -> &[&'static str] {
        &self.outcomes
    }

    /// Whether there is this task.
    #[must_use]
    pub fn has_task(&self, name: &str) -> bool {
        self.tasks.contains(&name)
    }

    /// Whether there is this outcome.
    #[must_use]
    pub fn has_outcome(&self, name: &str) -> bool {
        self.outcomes.contains(&name)
    }

    /// The outcome of [`failed`](Self::failed).
    #[must_use]
    pub fn failed_outcome(&self) -> Option<&'static str> {
        self.failed
    }

    /// The outcome of [`handed_over`](Self::handed_over).
    #[must_use]
    pub fn handed_over_outcome(&self) -> Option<&'static str> {
        self.handed_over
    }
}

/// The start of a text with at most `chars` characters, without NUL, which Postgres cannot store.
#[must_use]
pub fn cut(text: &str, chars: usize) -> String {
    text.chars().filter(|&c| c != '\0').take(chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outcome_with_a_meaning_is_one_of_all() {
        let catalog = RunCatalog::new(&["reply"], &["replied", "error"])
            .failed("error")
            .handed_over("asked");
        assert_eq!(catalog.outcomes(), ["replied", "error", "asked"]);
        assert!(catalog.has_outcome("asked") && !catalog.has_outcome("handoff"));
        assert!(catalog.has_task("reply") && !catalog.has_task("digest"));
        assert_eq!(catalog.failed_outcome(), Some("error"));
        assert_eq!(catalog.handed_over_outcome(), Some("asked"));
    }

    #[test]
    fn a_text_is_cut_between_characters() {
        assert_eq!(cut("سلام\0 دنیا", 5), "سلام ");
        assert_eq!(cut("", 5), "");
    }
}
