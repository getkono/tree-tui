//! Line facets: kinds of lines the code lens can hide.
//!
//! A facet names a set of lines. Two sorts exist, and they hide differently:
//!
//! - **Roles** say *which lines* a facet covers — test code, generated files,
//!   benchmarks and examples. The code layer keeps every line's
//!   [`Roles`](hangshu::Roles); hiding a role drops the lines that have it from
//!   every column.
//! - **Kinds** say *which column* a facet drops from the `lines` total —
//!   comments and blanks. Their own columns keep showing them.
//!
//! Hiding is view state ([`Hidden`]): the cached layer holds every line, so
//! a toggle re-reads it and never recomputes it.

use hangshu::{Counts, Roles};

/// One hideable kind of line. Exhaustive on purpose, like `Lens`: adding a
/// facet turns every site that must handle it into a compile error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Facet {
    Test,
    Generated,
    BenchExample,
    Comment,
    Blank,
}

impl Facet {
    /// Every facet, in display order.
    pub const ALL: [Facet; 5] = [
        Facet::Test,
        Facet::Generated,
        Facet::BenchExample,
        Facet::Comment,
        Facet::Blank,
    ];

    /// The name used in the header chips, help, and `--hide`.
    pub fn label(self) -> &'static str {
        match self {
            Facet::Test => "test",
            Facet::Generated => "generated",
            Facet::BenchExample => "bench",
            Facet::Comment => "comment",
            Facet::Blank => "blank",
        }
    }

    /// What the facet covers, spelled out for the help screen. Usually the
    /// label; `bench` keeps its short label in the header chip and `--hide`,
    /// but also hides `examples/`, so its help row says so.
    pub fn description(self) -> &'static str {
        match self {
            Facet::BenchExample => "bench / example",
            _ => self.label(),
        }
    }

    /// The key that toggles it.
    pub fn key(self) -> char {
        match self {
            Facet::Test => 't',
            Facet::Generated => 'n',
            Facet::BenchExample => 'o',
            Facet::Comment => 'c',
            Facet::Blank => 'b',
        }
    }

    /// The facet with this `--hide` name, if any.
    pub fn from_label(label: &str) -> Option<Facet> {
        Self::ALL.into_iter().find(|facet| facet.label() == label)
    }

    /// The roles this facet hides; none for the kinds.
    fn roles(self) -> Roles {
        match self {
            Facet::Test => Roles::TEST,
            Facet::Generated => Roles::GENERATED,
            Facet::BenchExample => Roles::BENCH | Roles::EXAMPLE,
            Facet::Comment | Facet::Blank => Roles::NONE,
        }
    }

    fn bit(self) -> u8 {
        match self {
            Facet::Test => 1,
            Facet::Generated => 1 << 1,
            Facet::BenchExample => 1 << 2,
            Facet::Comment => 1 << 3,
            Facet::Blank => 1 << 4,
        }
    }
}

/// The facets currently hidden. Empty by default: every line counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Hidden(u8);

impl Hidden {
    pub fn contains(self, facet: Facet) -> bool {
        self.0 & facet.bit() != 0
    }

    pub fn insert(&mut self, facet: Facet) {
        self.0 |= facet.bit();
    }

    pub fn toggle(&mut self, facet: Facet) {
        self.0 ^= facet.bit();
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The hidden facets, in display order.
    pub fn iter(self) -> impl Iterator<Item = Facet> {
        Facet::ALL.into_iter().filter(move |&f| self.contains(f))
    }

    /// The roles whose lines are hidden.
    pub fn roles(self) -> Roles {
        self.iter()
            .fold(Roles::NONE, |roles, facet| roles | facet.roles())
    }

    /// The lines of `counts` that count toward `lines`: all but the hidden kinds.
    pub fn counted(self, counts: Counts) -> u64 {
        let of = |facet, lines| if self.contains(facet) { 0 } else { lines };
        counts.code + of(Facet::Comment, counts.comments) + of(Facet::Blank, counts.blanks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CodeData;

    #[test]
    fn facets_have_distinct_keys_bits_and_labels() {
        for (i, a) in Facet::ALL.iter().enumerate() {
            for b in &Facet::ALL[i + 1..] {
                assert_ne!(a.key(), b.key());
                assert_ne!(a.bit(), b.bit());
                assert_ne!(a.label(), b.label());
            }
            assert_eq!(Facet::from_label(a.label()), Some(*a));
        }
        assert_eq!(Facet::from_label("nope"), None);
    }

    #[test]
    fn hidden_toggles_and_maps_to_roles() {
        let mut hidden = Hidden::default();
        assert!(hidden.is_empty());
        hidden.toggle(Facet::Test);
        hidden.insert(Facet::Blank);
        assert!(hidden.contains(Facet::Test) && hidden.contains(Facet::Blank));
        assert_eq!(hidden.roles(), Roles::TEST);
        assert_eq!(
            hidden.iter().collect::<Vec<_>>(),
            [Facet::Test, Facet::Blank]
        );
        hidden.toggle(Facet::Test);
        assert!(!hidden.contains(Facet::Test));
        assert_eq!(hidden.roles(), Roles::NONE);
    }

    #[test]
    fn counted_leaves_out_only_the_hidden_kinds() {
        let counts = CodeData::sample(&[("a.rs", 5, 3, 2)]).total();
        let mut hidden = Hidden::default();
        assert_eq!(hidden.counted(counts), 10);
        hidden.insert(Facet::Comment);
        assert_eq!(hidden.counted(counts), 7);
        hidden.insert(Facet::Blank);
        assert_eq!(hidden.counted(counts), 5);
        hidden.insert(Facet::Test); // a role facet does not touch the kinds
        assert_eq!(hidden.counted(counts), 5);
    }
}
