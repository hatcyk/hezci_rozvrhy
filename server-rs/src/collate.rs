//! String ordering as the Node server gets it from ICU, so that lists come out
//! in the same order (and the Czech alphabet is respected: c < č < d, h < ch < i).
use icu_collator::preferences::CollationNumericOrdering;
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use icu_locale_core::locale;
use std::cmp::Ordering;
use std::sync::LazyLock;

static CZECH_NUMERIC: LazyLock<CollatorBorrowed<'static>> = LazyLock::new(|| {
    let mut prefs = CollatorPreferences::from(locale!("cs"));
    prefs.numeric_ordering = Some(CollationNumericOrdering::True);
    Collator::try_new(prefs, Default::default()).expect("collation data for cs is compiled in")
});

static ROOT: LazyLock<CollatorBorrowed<'static>> = LazyLock::new(|| {
    Collator::try_new(Default::default(), Default::default()).expect("root collation data is compiled in")
});

/// `new Intl.Collator('cs', { numeric: true }).compare(a, b)` (backend/aggregates.js).
pub fn compare_czech_numeric(a: &str, b: &str) -> Ordering {
    CZECH_NUMERIC.compare(a, b)
}

/// `a.localeCompare(b)` without a locale: Node then uses the locale of the
/// process, which is en-US on the servers (root collation order).
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    ROOT.compare(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(mut items: Vec<&'static str>, by: fn(&str, &str) -> Ordering) -> Vec<&'static str> {
        items.reverse();
        items.sort_by(|a, b| by(a, b));
        items
    }

    // Both expected orders were produced by Node 24 (ICU) on the same lists.
    #[test]
    fn czech_numeric_order_matches_node() {
        let expected = CZECH_EXPECTED.to_vec();
        assert_eq!(sorted(expected.clone(), compare_czech_numeric), expected);
    }

    /// Leading zeros do not count with numeric ordering: equal, as in Node.
    #[test]
    fn numeric_ordering_ignores_leading_zeros() {
        assert_eq!(compare_czech_numeric("01", "1"), Ordering::Equal);
        assert_eq!(compare_czech_numeric("2", "10"), Ordering::Less);
        assert_eq!(locale_compare("2", "10"), Ordering::Greater);
    }

    #[test]
    fn default_locale_order_matches_node() {
        let expected = ROOT_EXPECTED.to_vec();
        assert_eq!(sorted(expected.clone(), locale_compare), expected);
    }

    const CZECH_EXPECTED: &[&str] = &[
        "_a", "-a", ".a", "(a)", "1", "1.a", "1.A", "1.AT", "1.B", "1.sk", "2", "2.A", "2.sk", "4.DS", "10.C", "11", "101", "102a", "a", "A", "a_b", "a-b", "A12", "ábel", "Ábel", "C1", "C12", "cesta", "Cibulka", "Č2", "Č12", "čaj", "Čermák", "Černý", "čj", "dálka", "Dílny 3", "Ďuriš", "Dvořák", "H2", "Hruška", "ch", "Ch1", "Chalupa", "I1", "Ivanov", "Rezek", "Růžička", "Řezníček", "Simek", "Sklad", "Svoboda", "Šatna", "Šimek", "Tv", "Tv1", "TVk1", "Úlehla", "Urban", "xtvd", "Zahrada", "Zeman", "Žabka", "Žák",
    ];
    const ROOT_EXPECTED: &[&str] = &[
        "_a", "-a", ".a", "(a)", "001", "01", "1", "1.a", "1.A", "1.AT", "1.B", "1.sk", "10.C", "101", "102a", "11", "2", "2.A", "2.sk", "4.DS", "a", "A", "a_b", "a-b", "A12", "ábel", "Ábel", "C1", "C12", "Č12", "Č2", "čaj", "Čermák", "Černý", "cesta", "ch", "Ch1", "Chalupa", "Cibulka", "čj", "dálka", "Dílny 3", "Ďuriš", "Dvořák", "H2", "Hruška", "I1", "Ivanov", "Rezek", "Řezníček", "Růžička", "Šatna", "Simek", "Šimek", "Sklad", "Svoboda", "Tv", "Tv1", "TVk1", "Úlehla", "Urban", "xtvd", "Žabka", "Zahrada", "Žák", "Zeman",
    ];
}
