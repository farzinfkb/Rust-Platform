//! Key registries: open sets of string keys that an app fills at startup (permissions, audit
//! sources, media purposes, notification kinds, ...). A registry validates keys; it appears in
//! the OpenAPI document only when the app opts in with [`crate::Api::key_component`], which
//! replaces an existing component of the same name with a closed enum of the registered keys.

use serde_json::{Value, json};

/// A named, ordered set of string keys with per-key metadata.
#[derive(Debug, Clone)]
pub struct KeyRegistry<M: 'static> {
    name: &'static str,
    items: Vec<(&'static str, M)>,
}

impl<M> KeyRegistry<M> {
    /// An empty registry. `name` is the OpenAPI component it may replace.
    #[must_use]
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            items: Vec::new(),
        }
    }

    /// The component name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Adds a key; keys keep registration order.
    ///
    /// # Panics
    /// On a duplicate key: registries are filled at startup, so this is a programming error.
    pub fn add(&mut self, key: &'static str, meta: M) -> &mut Self {
        assert!(
            !self.contains(key),
            "{}: duplicate registry key {key}",
            self.name
        );
        self.items.push((key, meta));
        self
    }

    /// Metadata of `key`; `None` when it is not registered.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&M> {
        self.items.iter().find(|(k, _)| *k == key).map(|(_, m)| m)
    }

    /// Whether `key` is registered.
    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        self.items.iter().any(|(k, _)| *k == key)
    }

    /// The registered key that equals `key`, as a `'static` str.
    #[must_use]
    pub fn key(&self, key: &str) -> Option<&'static str> {
        self.items.iter().find(|(k, _)| *k == key).map(|(k, _)| *k)
    }

    /// The keys in registration order.
    pub fn keys(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.items.iter().map(|(k, _)| *k)
    }

    /// Keys with their metadata, in registration order.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &M)> + '_ {
        self.items.iter().map(|(k, m)| (*k, m))
    }

    /// Number of registered keys.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether no key has been registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The closed-enum JSON Schema of the registered keys.
    #[must_use]
    pub fn schema(&self) -> Value {
        json!({"type": "string", "enum": self.keys().collect::<Vec<_>>()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_order_and_metadata() {
        let mut r = KeyRegistry::new("Purpose");
        r.add("b", 2).add("a", 1);
        assert_eq!(r.keys().collect::<Vec<_>>(), ["b", "a"]);
        assert_eq!(r.get("a"), Some(&1));
        assert!(r.contains("b") && !r.contains("c"));
        assert_eq!(r.schema(), json!({"type": "string", "enum": ["b", "a"]}));
    }

    #[test]
    #[should_panic(expected = "duplicate registry key")]
    fn duplicate_key_panics() {
        KeyRegistry::new("X").add("a", ()).add("a", ());
    }
}
