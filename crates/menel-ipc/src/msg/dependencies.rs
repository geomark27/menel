//! Dependency rules of queue tracks, validated the same way by the workspace and the host.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::MAX_QUEUE_TRACKS;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackRule {
    /// Names of tracks of the same queue that must be verified first.
    pub depends_on: Vec<String>,
    /// Program and arguments, run without a shell. Empty means no check.
    pub check: Vec<String>,
}

/// `rules[i]` belongs to `names[i]`. Dependencies may name later tracks; every prerequisite needs
/// a check, since only a passed check releases its dependents.
pub fn validate_dependencies(names: &[String], rules: &[TrackRule]) -> Result<(), String> {
    if names.len() != rules.len() {
        return Err(format!(
            "{} tracks but {} dependency rules",
            names.len(),
            rules.len()
        ));
    }
    if names.len() > MAX_QUEUE_TRACKS {
        return Err(format!("a queue takes at most {MAX_QUEUE_TRACKS} tracks"));
    }
    let mut index = HashMap::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        if index.insert(name.as_str(), i).is_some() {
            return Err(format!("duplicate track name `{name}`"));
        }
    }
    let mut needs: Vec<Vec<usize>> = Vec::with_capacity(rules.len());
    for (i, (name, rule)) in names.iter().zip(rules).enumerate() {
        if rule.check.first().is_some_and(|p| p.trim().is_empty()) {
            return Err(format!("track `{name}`: `check` has a blank program"));
        }
        if rule.check.iter().any(|a| a.contains('\0')) {
            return Err(format!("track `{name}`: `check` contains a NUL character"));
        }
        let mut deps = Vec::new();
        for dep in &rule.depends_on {
            let Some(&j) = index.get(dep.as_str()) else {
                return Err(format!("track `{name}`: unknown dependency `{dep}`"));
            };
            if j == i {
                return Err(format!("track `{name}`: cannot depend on itself"));
            }
            if deps.contains(&j) {
                return Err(format!("track `{name}`: duplicate dependency `{dep}`"));
            }
            if rules[j].check.is_empty() {
                return Err(format!(
                    "track `{dep}`: needs a `check` because `{name}` depends on it"
                ));
            }
            deps.push(j);
        }
        needs.push(deps);
    }
    let mut done = vec![false; names.len()];
    loop {
        let ready: Vec<usize> = (0..names.len())
            .filter(|&i| !done[i] && needs[i].iter().all(|&j| done[j]))
            .collect();
        if ready.is_empty() {
            break;
        }
        for i in ready {
            done[i] = true;
        }
    }
    let blocked: Vec<&str> = names
        .iter()
        .zip(&done)
        .filter(|(_, done)| !**done)
        .map(|(name, _)| name.as_str())
        .collect();
    if blocked.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "dependencies form a cycle; blocked tracks: {}",
            blocked.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(tracks: &[(&str, &[&str], &[&str])]) -> Result<(), String> {
        let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let names: Vec<String> = tracks.iter().map(|t| t.0.to_string()).collect();
        let rules: Vec<TrackRule> = tracks
            .iter()
            .map(|t| TrackRule {
                depends_on: owned(t.1),
                check: owned(t.2),
            })
            .collect();
        validate_dependencies(&names, &rules)
    }

    #[test]
    fn forward_links_and_optional_checks_are_accepted() {
        assert_eq!(
            run(&[
                ("web", &["api", "db"], &[]),
                ("api", &["db"], &["make", ""]),
                ("db", &[], &["true"]),
                ("docs", &[], &[]),
            ]),
            Ok(())
        );
    }

    #[test]
    fn invalid_graphs_are_rejected() {
        let ok: &[&str] = &["true"];
        for (tracks, expected) in [
            (vec![("a", &[][..], ok), ("a", &[], ok)], "duplicate track"),
            (vec![("a", &["x"][..], ok)], "unknown dependency"),
            (vec![("a", &["a"][..], ok)], "itself"),
            (
                vec![("a", &[][..], ok), ("b", &["a", "a"], &[])],
                "duplicate dependency",
            ),
            (
                vec![("a", &[][..], &[][..]), ("b", &["a"], &[])],
                "needs a `check`",
            ),
            (vec![("a", &[][..], &[" "][..])], "blank program"),
            (vec![("a", &[][..], &["git", "a\0b"][..])], "NUL"),
            (
                vec![("a", &["b"][..], ok), ("b", &["c"], ok), ("c", &["a"], ok)],
                "cycle",
            ),
        ] {
            let msg = run(&tracks).unwrap_err();
            assert!(msg.contains(expected), "{msg}");
        }
    }

    #[test]
    fn lengths_and_size_are_bounded() {
        let names: Vec<String> = (0..=MAX_QUEUE_TRACKS).map(|i| i.to_string()).collect();
        let rules = vec![TrackRule::default(); names.len()];
        assert!(validate_dependencies(&names, &rules).is_err());
        assert!(validate_dependencies(&names[1..], &rules[1..]).is_ok());
        assert!(validate_dependencies(&names[..2], &rules[..1]).is_err());
    }
}
