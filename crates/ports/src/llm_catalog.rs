//! What models there are, what they can do and what they cost. `kit-llm` implements it.

use async_trait::async_trait;

/// Looks models up by their route (see [`crate::llm_chat::ModelSelector`]).
///
/// The catalog is a public list that can be out of reach, and a direct provider can have models it does
/// not know. So nothing here is a reason to refuse a model except [`ModelCheck::Lacks`] and
/// [`ModelCheck::Unknown`].
#[async_trait]
pub trait ModelCatalogPort: Send + Sync {
    /// All models, by name. `None` when the list cannot be read and no older copy is there.
    async fn list(&self) -> Option<Vec<ModelInfo>>;

    /// One model. `None` when it is not in the list or the list cannot be read.
    async fn info(&self, route: &str) -> Option<ModelInfo>;

    /// Whether a model exists and can do what is needed.
    async fn check(&self, route: &str, needs: &[ModelNeed]) -> ModelCheck;
}

/// A model of the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ModelInfo {
    /// Its route.
    pub id: String,
    /// Its name for people.
    pub name: String,
    /// Tokens of prompt and answer together.
    pub context_length: Option<u32>,
    /// `None` when unknown, which is not free of charge.
    pub price: Option<ModelPrice>,
    /// `None` when the catalog does not say.
    pub caps: Option<ModelCaps>,
}

impl ModelInfo {
    /// A model of which only the name is known.
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        ModelInfo {
            id: id.into(),
            name: name.into(),
            context_length: None,
            price: None,
            caps: None,
        }
    }
}

/// Millionths of a US dollar per million tokens: 0.15 dollars per million is 150 000.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ModelPrice {
    /// Of the prompt.
    pub input_micro_usd_per_mtok: u64,
    /// Of the answer.
    pub output_micro_usd_per_mtok: u64,
}

impl ModelPrice {
    /// The price of the prompt and that of the answer.
    #[must_use]
    pub fn new(input_micro_usd_per_mtok: u64, output_micro_usd_per_mtok: u64) -> Self {
        ModelPrice {
            input_micro_usd_per_mtok,
            output_micro_usd_per_mtok,
        }
    }

    /// The cost of a call in millionths of a US dollar, rounded up so that a ledger is never below the bill.
    /// Discounts for cached tokens are not taken off.
    #[must_use]
    pub fn cost_micro_usd(&self, input_tokens: u32, output_tokens: u32) -> u64 {
        let of = |tokens: u32, price: u64| u128::from(tokens) * u128::from(price);
        let sum = of(input_tokens, self.input_micro_usd_per_mtok)
            + of(output_tokens, self.output_micro_usd_per_mtok);
        u64::try_from(sum.div_ceil(1_000_000)).unwrap_or(u64::MAX)
    }
}

/// What a model can do. The default is nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts, each asked for on its own"
)]
pub struct ModelCaps {
    /// Call tools.
    pub tools: bool,
    /// Read pictures.
    pub image: bool,
    /// Read documents.
    pub file: bool,
    /// Hear recordings.
    pub audio: bool,
}

impl ModelCaps {
    /// Whether it can do this.
    #[must_use]
    pub fn has(&self, need: ModelNeed) -> bool {
        match need {
            ModelNeed::Tools => self.tools,
            ModelNeed::Image => self.image,
            ModelNeed::File => self.file,
            ModelNeed::Audio => self.audio,
        }
    }
}

/// What a use needs from a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelNeed {
    /// Calling tools.
    Tools,
    /// Reading pictures.
    Image,
    /// Reading documents.
    File,
    /// Hearing recordings.
    Audio,
}

/// The answer of [`ModelCatalogPort::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCheck {
    /// Use it. Also said of a direct model that the catalog does not know.
    Ok,
    /// There is no such model, or the route is none.
    Unknown,
    /// The catalog cannot be read. Not a reason to refuse the model.
    Unreachable,
    /// The model cannot do this.
    Lacks(ModelNeed),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cost_is_rounded_up_and_does_not_overflow() {
        let p = ModelPrice::new;
        assert_eq!(p(150_000, 600_000).cost_micro_usd(0, 0), 0);
        assert_eq!(p(150_000, 600_000).cost_micro_usd(1, 0), 1);
        // 0.15 + 0.6 is one millionth, not two: only the sum is rounded.
        assert_eq!(p(150_000, 600_000).cost_micro_usd(1, 1), 1);
        assert_eq!(p(3_000_000, 15_000_000).cost_micro_usd(1_000, 200), 6_000);
        assert_eq!(p(0, 0).cost_micro_usd(u32::MAX, u32::MAX), 0);
        assert_eq!(
            p(u64::MAX, u64::MAX).cost_micro_usd(u32::MAX, u32::MAX),
            u64::MAX
        );
    }
}
