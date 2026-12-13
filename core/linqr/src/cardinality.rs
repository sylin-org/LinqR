//! Boolean questions about the number of rows selected by a query.

/// A question that can be answered from a bounded count of selected rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cardinality {
    AtLeast(usize),
    ExactlyOne,
}

impl Cardinality {
    /// The number of rows at which observing more rows cannot change the answer.
    pub fn bound(self) -> usize {
        match self {
            Self::AtLeast(n) => n,
            Self::ExactlyOne => 2,
        }
    }

    /// An answer that is independent of any further selected rows.
    pub fn decisive(self, selected: usize) -> Option<bool> {
        (selected >= self.bound()).then(|| self.finish(selected))
    }

    /// The answer when the input ends or the bound has been reached.
    pub fn finish(self, selected: usize) -> bool {
        match self {
            Self::AtLeast(n) => selected >= n,
            Self::ExactlyOne => selected == 1,
        }
    }
}
