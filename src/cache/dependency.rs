//! Dependency sets and freshness evaluation for durable cache artifacts.
//!
//! Identities are the host's: this module only stores what it is given and
//! compares sets by exact identity. A source dependency is `(source_id,
//! revision_id)` as declared by the producer at recording time; a procedure
//! dependency is `(procedure_id, version)`. Deciding which revisions exist,
//! how they order, and what a correction means is corpus and maintenance
//! policy (W10), not this store's business.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::contracts::{RevisionId, SourceId};

/// The declared dependencies of a recorded execution, sorted and
/// deduplicated. Set membership carries no ordering meaning.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DependencyVersions {
    sources: BTreeSet<(SourceId, RevisionId)>,
    procedures: BTreeSet<(String, String)>,
}

impl DependencyVersions {
    pub fn new(sources: Vec<(SourceId, RevisionId)>, procedures: Vec<(String, String)>) -> Self {
        Self {
            sources: sources.into_iter().collect(),
            procedures: procedures.into_iter().collect(),
        }
    }

    pub fn sources(&self) -> impl Iterator<Item = &(SourceId, RevisionId)> {
        self.sources.iter()
    }

    pub fn procedures(&self) -> impl Iterator<Item = &(String, String)> {
        self.procedures.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty() && self.procedures.is_empty()
    }

    /// The stored dependencies a view does not hold at the recorded
    /// identity, in stable order: absent entirely, or the same source or
    /// procedure held at a different revision or version. An empty result
    /// means every stored dependency is held at exactly the recorded
    /// identity.
    pub fn unsatisfied_by(&self, view: &Self) -> Vec<(String, String)> {
        let mut unsatisfied = Vec::new();
        for (source, revision) in &self.sources {
            if !view.sources.contains(&(source.clone(), revision.clone())) {
                unsatisfied.push((source.as_str().to_owned(), revision.as_str().to_owned()));
            }
        }
        for (procedure, version) in &self.procedures {
            if !view
                .procedures
                .contains(&(procedure.clone(), version.clone()))
            {
                unsatisfied.push((procedure.clone(), version.clone()));
            }
        }
        unsatisfied
    }

    /// Ids for which this declaration holds more than one revision (for
    /// sources) or version (for procedures), in stable order. Such a
    /// declaration is not a view of what is held: it is ambiguous, and
    /// freshness against it is undefined. A consumer must declare one
    /// identity per source and per procedure; the durable store refuses
    /// ambiguous views with a typed error instead of choosing among the
    /// declared versions.
    pub fn ambiguous_ids(&self) -> Vec<String> {
        let mut ambiguous: BTreeSet<String> = BTreeSet::new();
        for window in self.sources.iter().collect::<Vec<_>>().windows(2) {
            if window[0].0 == window[1].0 {
                ambiguous.insert(window[0].0.as_str().to_owned());
            }
        }
        for window in self.procedures.iter().collect::<Vec<_>>().windows(2) {
            if window[0].0 == window[1].0 {
                ambiguous.insert(window[0].0.clone());
            }
        }
        ambiguous.into_iter().collect()
    }
}

/// Why an artifact is not fresh with respect to a declared dependency view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StaleReason {
    /// The view does not hold these stored dependencies at the recorded
    /// identity, as `(id, revision_or_version)` pairs naming what was
    /// recorded. Sources and procedures that are absent from the view
    /// altogether cannot be distinguished from ones the view holds at
    /// another identity, because a view declares only what it holds; the
    /// recorded identity is what callers must reconcile against.
    MissingDependencies(Vec<(String, String)>),
}

/// The verdict of evaluating an artifact's stored dependencies against a
/// declared view. This is a pure computation over recorded data: it reads
/// no storage, mutates nothing and invalidates nothing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Freshness {
    /// Every stored dependency is held by the view at exactly the recorded
    /// identity.
    Fresh,
    /// At least one stored dependency is not held at the recorded identity.
    Stale(StaleReason),
}

/// Evaluate stored dependencies against a held view. Used by the pure
/// freshness verdict and by the durable store's lookup.
pub(crate) fn evaluate(stored: &DependencyVersions, view: &DependencyVersions) -> Freshness {
    let missing = stored.unsatisfied_by(view);
    if missing.is_empty() {
        Freshness::Fresh
    } else {
        Freshness::Stale(StaleReason::MissingDependencies(missing))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str) -> SourceId {
        SourceId::new(id).expect("valid source id")
    }

    fn revision(hex: &str) -> RevisionId {
        let mut padded = String::from("sha256:");
        padded.push_str(hex);
        while padded.len() < "sha256:".len() + 64 {
            padded.push('0');
        }
        RevisionId::new(padded).expect("valid revision id")
    }

    fn versions(sources: &[(&str, &str)], procedures: &[(&str, &str)]) -> DependencyVersions {
        DependencyVersions::new(
            sources
                .iter()
                .map(|(id, rev)| (source(id), revision(rev)))
                .collect(),
            procedures
                .iter()
                .map(|(id, ver)| ((*id).to_owned(), (*ver).to_owned()))
                .collect(),
        )
    }

    #[test]
    fn holding_every_recorded_identity_is_fresh() {
        let stored = versions(&[("doc-a", "aa1")], &[("extractor", "v3")]);
        let view = versions(&[("doc-a", "aa1")], &[("extractor", "v3")]);
        assert_eq!(evaluate(&stored, &view), Freshness::Fresh);
    }

    #[test]
    fn a_source_held_at_another_revision_is_stale_not_fresh() {
        let stored = versions(&[("doc-a", "aa1")], &[]);
        let view = versions(&[("doc-a", "aa2")], &[]);
        assert_eq!(
            evaluate(&stored, &view),
            Freshness::Stale(StaleReason::MissingDependencies(vec![(
                "doc-a".into(),
                revision("aa1").as_str().into()
            )]))
        );
    }

    #[test]
    fn a_different_procedure_version_is_stale() {
        let stored = versions(&[], &[("extractor", "v3")]);
        let view = versions(&[], &[("extractor", "v4")]);
        assert_eq!(
            evaluate(&stored, &view),
            Freshness::Stale(StaleReason::MissingDependencies(vec![(
                "extractor".into(),
                "v3".into()
            )]))
        );
    }

    #[test]
    fn one_unheld_source_does_not_make_other_sources_stale() {
        let stored = versions(&[("doc-a", "aa1"), ("doc-b", "bb1")], &[]);
        let view = versions(&[("doc-a", "aa1"), ("doc-b", "bb1")], &[]);
        assert_eq!(evaluate(&stored, &view), Freshness::Fresh);
        let partial = versions(&[("doc-a", "aa1")], &[]);
        assert_eq!(
            evaluate(&stored, &partial),
            Freshness::Stale(StaleReason::MissingDependencies(vec![(
                "doc-b".into(),
                revision("bb1").as_str().into()
            )]))
        );
    }

    #[test]
    fn the_report_is_stably_ordered_and_names_recorded_identities() {
        let stored = versions(&[("doc-b", "bb2"), ("doc-a", "aa1")], &[("p", "v1")]);
        let view = versions(&[("doc-b", "bb3"), ("doc-a", "aa0")], &[]);
        let Freshness::Stale(StaleReason::MissingDependencies(missing)) = evaluate(&stored, &view)
        else {
            panic!("a view holding different identities is stale");
        };
        assert_eq!(
            missing,
            vec![
                ("doc-a".into(), revision("aa1").as_str().into()),
                ("doc-b".into(), revision("bb2").as_str().into()),
                ("p".into(), "v1".into()),
            ]
        );
    }

    #[test]
    fn an_empty_view_holds_nothing_recorded() {
        let stored = versions(&[("doc-a", "aa1")], &[]);
        assert!(matches!(
            evaluate(&stored, &DependencyVersions::default()),
            Freshness::Stale(StaleReason::MissingDependencies(_))
        ));
        // An artifact recorded with no dependencies is always fresh.
        assert_eq!(
            evaluate(
                &DependencyVersions::default(),
                &versions(&[("doc-a", "aa1")], &[])
            ),
            Freshness::Fresh
        );
    }

    #[test]
    fn sets_are_deduplicated_and_sorted() {
        let duplicates = versions(&[("doc-b", "bb1"), ("doc-a", "aa1"), ("doc-b", "bb1")], &[]);
        let single = versions(&[("doc-a", "aa1"), ("doc-b", "bb1")], &[]);
        assert_eq!(duplicates, single);
        let held: Vec<String> = duplicates
            .sources()
            .map(|(source, _)| source.as_str().to_owned())
            .collect();
        assert_eq!(held, vec!["doc-a", "doc-b"]);
    }

    #[test]
    fn a_declaration_holding_two_versions_of_one_id_is_ambiguous() {
        let unique = versions(&[("doc-a", "aa1"), ("doc-b", "bb1")], &[("p", "v1")]);
        assert!(unique.ambiguous_ids().is_empty());
        let both = versions(
            &[("doc-a", "aa1"), ("doc-a", "aa2"), ("doc-b", "bb1")],
            &[("p", "v1"), ("p", "v2")],
        );
        assert_eq!(
            both.ambiguous_ids(),
            vec!["doc-a".to_owned(), "p".to_owned()]
        );
        // An ambiguous declaration holds no honest view: it reports itself.
        assert_eq!(
            both.ambiguous_ids(),
            vec!["doc-a".to_owned(), "p".to_owned()],
            "stable order, each id named once"
        );
    }
}
