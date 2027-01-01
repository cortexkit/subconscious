use std::{collections::BTreeSet, path::Path};

use super::CommandRunner;

pub(super) fn read(auth: &Path, runner: &mut dyn CommandRunner) -> Option<Grants> {
    let result = runner
        .run(&auth.to_string_lossy(), &["grants".into()])
        .ok()?;
    result
        .success
        .then(|| Grants::parse(&result.stdout))
        .flatten()
}

pub(super) struct Grants(BTreeSet<(String, String, String, String)>);

impl Grants {
    fn parse(output: &str) -> Option<Self> {
        let output = output.trim();
        if output == "no grants" {
            return Some(Self(BTreeSet::new()));
        }
        let mut lines = output.lines();
        // The vault's operator inventory has used this table since 0.9. Its
        // separate inventory of declarations does not prove a stored grant.
        if columns(lines.next()?)
            != [
                "KIND",
                "PRINCIPAL",
                "SELECTOR KIND",
                "SELECTOR",
                "OP",
                "REACHES",
                "GRANTED",
            ]
        {
            return None;
        }
        let mut tuples = BTreeSet::new();
        for line in lines {
            let fields = columns(line);
            let [kind, id, selector_kind, selector, operation, reaches, granted] =
                fields.as_slice()
            else {
                return None;
            };
            if !matches!(*selector_kind, "exact" | "category" | "audience")
                || !(matches!(*reaches, "token" | "account") || reaches.parse::<u64>().is_ok())
                || chrono::NaiveDateTime::parse_from_str(granted, "%Y-%m-%d %H:%M:%S").is_err()
            {
                return None;
            }
            tuples.insert((
                format!("{kind}:{id}"),
                (*selector_kind).into(),
                (*selector).into(),
                (*operation).into(),
            ));
        }
        (!tuples.is_empty()).then_some(Self(tuples))
    }

    pub(super) fn contains(
        &self,
        principal: &str,
        kind: &str,
        selector: &str,
        operation: &str,
    ) -> bool {
        self.0.iter().any(|(p, k, s, o)| {
            (p.as_str(), k.as_str(), s.as_str(), o.as_str())
                == (principal, kind, selector, operation)
        })
    }
}

fn columns(line: &str) -> Vec<&str> {
    line.split("  ")
        .map(str::trim)
        .filter(|column| !column.is_empty())
        .collect()
}
