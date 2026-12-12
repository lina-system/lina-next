//! Non-code run report (`RESULT.md`): header lines up to the first blank line, then body.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunResult {
    pub result: Outcome,
    pub title: String,
    pub stands: String,
    pub next: String,
    /// Produced filenames (excludes `RESULT.md`, which is the worker's report, not an output artifact).
    pub artifacts: Vec<String>,
    pub needs: String,
    pub body: String,
}

impl RunResult {
    /// Requires `result` (`done` or `blocked`), non-empty `stands`, and non-empty `next`.
    pub fn parse(text: &str) -> Option<RunResult> {
        let (header, body) = text.split_once("\n\n").unwrap_or((text, ""));
        let mut r = RunResult {
            result: Outcome::Done,
            title: String::new(),
            stands: String::new(),
            next: String::new(),
            artifacts: Vec::new(),
            needs: String::new(),
            body: body.trim().to_owned(),
        };
        let mut result = None;
        for line in header.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let v = value.trim();
            match key.trim() {
                "result" => {
                    result = Some(match v {
                        "done" => Outcome::Done,
                        "blocked" => Outcome::Blocked,
                        _ => return None,
                    });
                }
                "title" => r.title = v.to_owned(),
                "stands" => r.stands = v.to_owned(),
                "next" => r.next = v.to_owned(),
                "needs" => r.needs = v.to_owned(),
                "artifacts" => {
                    r.artifacts = v
                        .split(',')
                        .map(str::trim)
                        .filter(|n| !n.is_empty() && !is_result_file(n))
                        .map(str::to_owned)
                        .collect();
                }
                _ => {}
            }
        }
        r.result = result?;
        (!r.stands.is_empty() && !r.next.is_empty()).then_some(r)
    }
}

pub(crate) fn is_result_file(name: &str) -> bool {
    name.split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .eq(["RESULT.md"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_results_and_filters_self_artifact() {
        let full = "result: done\ntitle: Flights\nstands: Three options found.\nnext: Pick one.\n\
                    artifacts: flights.md, , prices.csv\nunknown: ignored\n\nThe cheapest leaves at 7.\n\nSee the file.\n";
        assert_eq!(
            RunResult::parse(full).unwrap(),
            RunResult {
                result: Outcome::Done,
                title: "Flights".into(),
                stands: "Three options found.".into(),
                next: "Pick one.".into(),
                artifacts: vec!["flights.md".into(), "prices.csv".into()],
                needs: String::new(),
                body: "The cheapest leaves at 7.\n\nSee the file.".into(),
            }
        );

        let self_art = RunResult::parse(
            "result: done\nstands: Written.\nnext: Read.\nartifacts: RESULT.md, ./RESULT.md, notes.md, docs/RESULT.md\n\nbody",
        )
        .unwrap();
        assert_eq!(self_art.artifacts, ["notes.md", "docs/RESULT.md"]);

        let blocked = RunResult::parse(
            "result: blocked\nstands: Nothing read.\nnext: Grant access.\n\nNo access to the site.",
        )
        .unwrap();
        assert_eq!(blocked.result, Outcome::Blocked);
        assert_eq!(blocked.title, "");
        assert!(blocked.artifacts.is_empty());
        assert_eq!(blocked.body, "No access to the site.");
    }

    #[test]
    fn invalid_results_do_not_parse() {
        for bad in [
            "title: Flights\n\nbody",
            "just words",
            "result: maybe\n\nbody",
            "result: done\nnext: Pick one.\n\nbody",
            "result: done\nstands: Three options found.\n\nbody",
        ] {
            assert_eq!(RunResult::parse(bad), None, "{bad}");
        }
    }
}
