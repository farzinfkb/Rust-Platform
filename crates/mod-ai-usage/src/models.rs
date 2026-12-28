//! Which model does a call: the first rule that matches and whose model is able, else the one of the task.

use kit_db::Uuid;
use kit_rules::Facts;
use ports::llm_catalog::{ModelCatalogPort, ModelCheck, ModelNeed};
use serde::Serialize;

use crate::{ModelRule, RuleSet};

/// What a workspace has set apart from rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelConfig {
    /// The model for everything.
    pub main: String,
    /// The one of this task, if it has one.
    pub task: Option<String>,
    /// What to try when the model does not answer. A rule can have its own instead.
    pub fallbacks: Vec<String>,
}

/// Where a model came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ModelSource {
    /// A rule.
    Rule {
        /// Its id.
        id: Uuid,
        /// Its name.
        name: String,
    },
    /// The model of the task.
    Task,
    /// The model for everything.
    Main,
}

/// Whether a model can read what a call brings, such as pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Reads {
    /// It can, or the call brings nothing.
    All,
    /// It cannot: say in words what was there.
    No,
    /// Nobody knows, for the catalog did not answer: better say it in words, too.
    Unknown,
}

/// Why a rule that matched was passed over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Why {
    /// There is no such model any more.
    Unknown,
    /// It cannot call tools.
    Tools,
    /// It cannot read pictures.
    Image,
    /// It cannot read files.
    File,
    /// It cannot hear.
    Audio,
}

impl From<ModelNeed> for Why {
    fn from(need: ModelNeed) -> Self {
        match need {
            ModelNeed::Tools => Self::Tools,
            ModelNeed::Image => Self::Image,
            ModelNeed::File => Self::File,
            ModelNeed::Audio => Self::Audio,
        }
    }
}

/// A rule that matched and was passed over. For the log of a run, so that people see why another model answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedRule {
    /// Its id.
    pub id: Uuid,
    /// Its name.
    pub name: String,
    /// The model that it names.
    pub model: String,
    /// Why.
    pub why: Why,
}

/// The model for a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedModel {
    /// Its route.
    pub model: String,
    /// What to try instead, each once and never the model itself. When the call brings something and the model reads it,
    /// only those that read it, too.
    pub fallbacks: Vec<String>,
    /// All of them, for when nothing is sent but text in the end.
    pub text_fallbacks: Vec<String>,
    /// Where it came from.
    pub source: ModelSource,
    /// Whether it can read what the call brings.
    pub reads: Reads,
    /// The rules that matched before and were passed over.
    pub skipped: Vec<SkippedRule>,
}

impl RuleSet {
    /// Chooses the model for a call that is about `facts` and brings `inputs` for the model to read.
    ///
    /// The model of a rule must be able to do the task and to read the inputs. One that the catalog does not know is
    /// passed over; while the catalog does not answer, every model counts as able. The models of the settings are used
    /// whatever the catalog says.
    pub async fn resolve(
        &self,
        catalog: &dyn ModelCatalogPort,
        config: &ModelConfig,
        facts: &Facts,
        inputs: &[ModelNeed],
    ) -> ResolvedModel {
        let need = self.task.need;
        let inputs: Vec<_> = inputs
            .iter()
            .copied()
            .filter(|one| Some(*one) != need)
            .collect();
        let mut skipped = Vec::new();
        for (rule, conditions) in &self.rules {
            if !conditions.matches(&self.schema, facts) {
                continue;
            }
            let able = catalog.check(&rule.model, need.as_slice()).await;
            let reads = catalog.check(&rule.model, &inputs).await;
            if let Some(why) = refused(able).or(refused(reads)) {
                skipped.push(passed_over(rule, why));
                continue;
            }
            let own = !rule.fallbacks.is_empty();
            let fallbacks = if own {
                &rule.fallbacks
            } else {
                &config.fallbacks
            };
            let source = ModelSource::Rule {
                id: rule.id,
                name: rule.name.clone(),
            };
            let chosen = Chosen {
                model: &rule.model,
                fallbacks,
                source,
                skipped,
            };
            return chosen.finish(catalog, &inputs).await;
        }
        let source = match config.task {
            Some(_) => ModelSource::Task,
            None => ModelSource::Main,
        };
        let chosen = Chosen {
            model: config.task.as_ref().unwrap_or(&config.main),
            fallbacks: &config.fallbacks,
            source,
            skipped,
        };
        chosen.finish(catalog, &inputs).await
    }
}

struct Chosen<'a> {
    model: &'a str,
    fallbacks: &'a [String],
    source: ModelSource,
    skipped: Vec<SkippedRule>,
}

impl Chosen<'_> {
    async fn finish(self, catalog: &dyn ModelCatalogPort, inputs: &[ModelNeed]) -> ResolvedModel {
        let mut all: Vec<String> = Vec::with_capacity(self.fallbacks.len());
        for one in self.fallbacks {
            if one != self.model && !all.contains(one) {
                all.push(one.clone());
            }
        }
        let reads = if inputs.is_empty() {
            Reads::All
        } else {
            match catalog.check(self.model, inputs).await {
                ModelCheck::Ok => Reads::All,
                ModelCheck::Unreachable => Reads::Unknown,
                ModelCheck::Unknown | ModelCheck::Lacks(_) => Reads::No,
            }
        };
        let mut fallbacks = Vec::with_capacity(all.len());
        for one in &all {
            let kept = inputs.is_empty()
                || reads != Reads::All
                || catalog.check(one, inputs).await == ModelCheck::Ok;
            if kept {
                fallbacks.push(one.clone());
            }
        }
        ResolvedModel {
            model: self.model.to_owned(),
            fallbacks,
            text_fallbacks: all,
            source: self.source,
            reads,
            skipped: self.skipped,
        }
    }
}

fn refused(check: ModelCheck) -> Option<Why> {
    match check {
        ModelCheck::Ok | ModelCheck::Unreachable => None,
        ModelCheck::Unknown => Some(Why::Unknown),
        ModelCheck::Lacks(need) => Some(need.into()),
    }
}

fn passed_over(rule: &ModelRule, why: Why) -> SkippedRule {
    SkippedRule {
        id: rule.id,
        name: rule.name.clone(),
        model: rule.model.clone(),
        why,
    }
}
