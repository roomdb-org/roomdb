use std::collections::BTreeMap;

/// How often each event happened. Tests assert that the interesting ones happened at all.
#[derive(Debug, Default)]
pub(crate) struct Counts(pub(crate) BTreeMap<&'static str, u64>);

impl Counts {
    pub(crate) fn bump(&mut self, what: &'static str) {
        *self.0.entry(what).or_default() += 1;
    }

    pub(crate) fn get(&self, what: &str) -> u64 {
        self.0.get(what).copied().unwrap_or(0)
    }

    pub(crate) fn merge(&mut self, other: &Counts) {
        for (&what, &n) in &other.0 {
            *self.0.entry(what).or_default() += n;
        }
    }
}
