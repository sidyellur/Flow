//! The server computes maximal common ancestors in PostgreSQL. The offline
//! store walks the same two-parent graph using revision summaries.

use std::collections::{btree_map::Entry, BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, PartialEq, Eq)]
pub enum Relation {
    Unrelated,
    /// Criss-cross: accept only identical trees, retaining both parents.
    Ambiguous,
    Integrated,
    FastForward,
    Diverged(String),
}

impl Relation {
    /// At most two distinct maximal bases are needed to decide what to do.
    pub fn from_bases<'a>(
        dest: &str,
        source: &str,
        bases: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut bases = bases.into_iter();
        match (bases.next(), bases.next()) {
            (None, _) => Self::Unrelated,
            (_, Some(_)) => Self::Ambiguous,
            (Some(id), _) if id == source => Self::Integrated,
            (Some(id), _) if id == dest => Self::FastForward,
            (Some(id), _) => Self::Diverged(id.to_owned()),
        }
    }
}

/// Propagate reachability from each tip over both parents. A maximal common
/// ancestor is a common node with no common child. Never pick a base by age.
pub fn walk<E>(
    dest: &str,
    source: &str,
    mut parents: impl FnMut(&str) -> Result<Vec<String>, E>,
) -> Result<Relation, E> {
    if dest == source {
        return Ok(Relation::Integrated);
    }
    // Probe both tips before deeper history. A one-save fast-forward must
    // not require reading all of the destination's previous revisions.
    let mut graph = BTreeMap::new();
    let mut todo = VecDeque::from([(dest.to_owned(), 1, source), (source.to_owned(), 2, dest)]);
    while let Some((id, flag, other)) = todo.pop_front() {
        let (flags, previous) = match graph.entry(id) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let previous = parents(e.key())?;
                e.insert((0, previous))
            }
        };
        if *flags & flag == 0 {
            *flags |= flag;
            if previous.iter().any(|id| id == other) {
                return Ok(Relation::from_bases(dest, source, [other]));
            }
            todo.extend(previous.iter().map(|id| (id.clone(), flag, other)));
        }
    }
    let mut common: BTreeSet<_> = graph
        .iter()
        .filter(|(_, (f, _))| *f == 3)
        .map(|(id, _)| id)
        .collect();
    for (_, previous) in graph.values().filter(|(f, _)| *f == 3) {
        for parent in previous {
            common.remove(parent);
        }
    }
    Ok(Relation::from_bases(
        dest,
        source,
        common.into_iter().map(String::as_str),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immediate_fast_forward_does_not_visit_older_history() {
        let parents = |id: &str| match id {
            "tip" => Ok(vec!["base".into()]),
            "base" => Ok(vec!["older".into()]),
            _ => Err(()),
        };
        assert_eq!(walk("base", "tip", parents), Ok(Relation::FastForward));
        assert_eq!(walk("tip", "base", parents), Ok(Relation::Integrated));
    }

    #[test]
    fn both_parents_count_and_criss_cross_never_picks_an_arbitrary_base() {
        let parents = |id: &str| -> Result<_, ()> {
            let ids: &[&str] = match id {
                "origin" | "other" => &[],
                "a" | "b" => &["origin"],
                "ab" => &["a", "b"],
                "ba" => &["b", "a"],
                "child" => &["ab", "ba"],
                _ => return Err(()),
            };
            Ok(ids.iter().map(|s| (*s).to_owned()).collect())
        };
        assert_eq!(walk("ab", "ab", parents), Ok(Relation::Integrated));
        assert_eq!(walk("ab", "b", parents), Ok(Relation::Integrated));
        assert_eq!(walk("b", "ab", parents), Ok(Relation::FastForward));
        assert_eq!(walk("ab", "ba", parents), Ok(Relation::Ambiguous));
        assert_eq!(walk("ab", "child", parents), Ok(Relation::FastForward));
        assert_eq!(
            walk("a", "b", parents),
            Ok(Relation::Diverged("origin".into()))
        );
        assert_eq!(walk("a", "other", parents), Ok(Relation::Unrelated));
        assert_eq!(walk("bad", "other", parents), Err(()));
    }
}
