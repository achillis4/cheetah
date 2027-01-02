//! What the test tools print: lists of tests, their results, and coverage.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use quick_xml::{Reader, events::Event};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framework {
    Cargo,
    Pytest,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestResult {
    pub outcome: Outcome,
    pub duration: Option<Duration>,
    pub output: String,
}

/// `cargo test -- --list --format terse` prints `module::name: test` for each test.
pub fn parse_cargo_list(output: &str) -> Vec<String> {
    let mut names = output
        .lines()
        .filter_map(|line| line.strip_suffix(": test"))
        .map(str::to_string)
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    names
}

/// libtest's results, by test name. Crates with tests of the same name are told apart by nothing
/// it prints, so a failure in any of them is kept.
pub fn parse_libtest(output: &str) -> BTreeMap<String, TestResult> {
    let mut results = BTreeMap::<String, TestResult>::new();
    let mut captured = BTreeMap::<String, String>::new();
    let mut capturing: Option<String> = None;
    for line in output.lines() {
        if let Some(name) = line
            .strip_prefix("---- ")
            .and_then(|rest| rest.strip_suffix(" stdout ----"))
        {
            capturing = Some(name.to_string());
            continue;
        }
        if line == "failures:" || line.starts_with("test result:") {
            capturing = None;
        }
        if let Some(name) = &capturing {
            let text = captured.entry(name.clone()).or_default();
            text.push_str(line);
            text.push('\n');
            continue;
        }
        let Some((name, state)) = line
            .strip_prefix("test ")
            .and_then(|rest| rest.rsplit_once(" ... "))
        else {
            continue;
        };
        let name = name.strip_suffix(" - should panic").unwrap_or(name);
        let outcome = if state == "ok" {
            Outcome::Passed
        } else if state.starts_with("FAILED") {
            Outcome::Failed
        } else if state.starts_with("ignored") {
            Outcome::Skipped
        } else {
            continue;
        };
        if results
            .get(name)
            .is_some_and(|result| result.outcome == Outcome::Failed)
        {
            continue;
        }
        results.insert(
            name.to_string(),
            TestResult {
                outcome,
                duration: None,
                output: String::new(),
            },
        );
    }
    for (name, output) in captured {
        if let Some(result) = results.get_mut(&name) {
            result.output = output.trim_end().to_string();
        }
    }
    results
}

/// `pytest --collect-only -q` prints one node id per line, then a summary.
pub fn parse_pytest_list(output: &str) -> Vec<String> {
    output
        .lines()
        .filter(|line| line.contains("::") && !line.starts_with(' '))
        .map(str::to_string)
        .collect()
}

/// The `classname` and `name` that pytest's JUnit report gives a node id.
fn junit_key(node_id: &str) -> (String, String) {
    // Parameters may contain anything, including the separator.
    let (path, parameters) = match node_id.find('[') {
        Some(start) => node_id.split_at(start),
        None => (node_id, ""),
    };
    let mut parts = path.split("::");
    let file = parts.next().unwrap_or_default();
    let mut class = file.strip_suffix(".py").unwrap_or(file).replace('/', ".");
    let mut rest = parts.collect::<Vec<_>>();
    let name = rest.pop().unwrap_or_default();
    for part in rest {
        class.push('.');
        class.push_str(part);
    }
    (class, format!("{name}{parameters}"))
}

/// The results of the asked-for node ids in pytest's JUnit report.
pub fn parse_junit(report: &str, node_ids: &[String]) -> Result<BTreeMap<String, TestResult>> {
    let wanted = node_ids
        .iter()
        .map(|id| (junit_key(id), id))
        .collect::<BTreeMap<_, _>>();
    let mut results = BTreeMap::new();
    let mut reader = Reader::from_str(report);
    let mut current: Option<(String, TestResult)> = None;
    let mut body = String::new();
    loop {
        let event = reader.read_event()?;
        let is_empty = matches!(event, Event::Empty(_));
        match event {
            Event::Start(element) | Event::Empty(element) => {
                let attribute = |name: &str| -> Result<String> {
                    Ok(match element.try_get_attribute(name)? {
                        Some(value) => value.unescape_value()?.into_owned(),
                        None => String::new(),
                    })
                };
                match element.name().as_ref() {
                    b"testcase" => {
                        body.clear();
                        let key = (attribute("classname")?, attribute("name")?);
                        let result = TestResult {
                            outcome: Outcome::Passed,
                            duration: attribute("time")?
                                .parse()
                                .ok()
                                .and_then(|time| Duration::try_from_secs_f64(time).ok()),
                            output: String::new(),
                        };
                        if let Some(id) = wanted.get(&key) {
                            if is_empty {
                                results.insert((*id).clone(), result);
                            } else {
                                current = Some(((*id).clone(), result));
                            }
                        }
                    }
                    tag @ (b"failure" | b"error" | b"skipped") => {
                        if let Some((_, result)) = &mut current {
                            result.outcome = if tag == b"skipped" {
                                Outcome::Skipped
                            } else {
                                Outcome::Failed
                            };
                            result.output = attribute("message")?;
                        }
                    }
                    _ => {}
                }
            }
            // The traceback, or what the test printed, which comes in pieces around entities.
            Event::Text(text) => body.push_str(&text.decode()?),
            Event::GeneralRef(reference) => {
                let entity = format!("&{};", reference.decode()?);
                body.push_str(&quick_xml::escape::unescape(&entity)?);
            }
            Event::End(element) => {
                if element.name().as_ref() == b"testcase"
                    && let Some((id, mut result)) = current.take()
                {
                    // A test that passed has nothing to explain.
                    if result.outcome != Outcome::Passed && !body.trim().is_empty() {
                        result.output.push('\n');
                        result.output.push_str(body.trim());
                    }
                    results.insert(id, result);
                }
            }
            Event::Eof => return Ok(results),
            _ => {}
        }
    }
}

/// For each file, whether each of its lines (counted from 1) was run.
pub type Coverage = BTreeMap<PathBuf, BTreeMap<u32, bool>>;

/// An `lcov.info` report, with relative paths taken from `root`.
pub fn parse_lcov(report: &str, root: &Path) -> Coverage {
    let mut coverage = Coverage::new();
    let mut file: Option<PathBuf> = None;
    for line in report.lines() {
        if let Some(path) = line.strip_prefix("SF:") {
            file = Some(root.join(path));
        } else if line == "end_of_record" {
            file = None;
        } else if let Some(data) = line.strip_prefix("DA:")
            && let Some(file) = &file
        {
            let mut fields = data.split(',');
            let number = fields.next().and_then(|field| field.parse::<u32>().ok());
            let count = fields.next().and_then(|field| field.parse::<u64>().ok());
            if let (Some(number), Some(count)) = (number, count) {
                let covered = coverage
                    .entry(file.clone())
                    .or_default()
                    .entry(number)
                    .or_insert(false);
                *covered |= count > 0;
            }
        }
    }
    coverage
}

pub fn percentage(lines: &BTreeMap<u32, bool>) -> u32 {
    let covered = lines.values().filter(|covered| **covered).count();
    (covered * 100 / lines.len().max(1)) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cargo_output() {
        assert_eq!(
            parse_cargo_list("b::two: test\na::one: test\n\n2 tests, 0 benchmarks\nx: bench\n"),
            ["a::one", "b::two"]
        );
        let results = parse_libtest(
            "running 3 tests\ntest a::one ... ok\ntest b::two ... FAILED\n\
             test c ... ignored, slow\ntest d - should panic ... ok\n\nfailures:\n\n\
             ---- b::two stdout ----\nthread panicked\nleft: 1\n\n\nfailures:\n    b::two\n\n\
             test result: FAILED. 2 passed;\n",
        );
        assert_eq!(results["a::one"].outcome, Outcome::Passed);
        assert_eq!(results["b::two"].outcome, Outcome::Failed);
        assert_eq!(results["b::two"].output, "thread panicked\nleft: 1");
        assert_eq!(results["c"].outcome, Outcome::Skipped);
        assert_eq!(results["d"].outcome, Outcome::Passed);
    }

    #[test]
    fn test_pytest_output() {
        let ids = parse_pytest_list(
            "tests/test_a.py::test_one\ntests/test_a.py::TestX::test_two[a::b]\n\n2 tests collected\n",
        );
        assert_eq!(ids.len(), 2);
        let report = r#"<?xml version="1.0"?><testsuites><testsuite>
            <testcase classname="tests.test_a" name="test_one" time="0.5" />
            <testcase classname="tests.test_a.TestX" name="test_two[a::b]" time="0.001">
              <failure message="assert 1 == 2">def test_two():
&gt;       assert 1 == 2</failure>
            </testcase></testsuite></testsuites>"#;
        let results = parse_junit(report, &ids).unwrap();
        assert_eq!(results[&ids[0]].outcome, Outcome::Passed);
        assert_eq!(results[&ids[0]].duration, Some(Duration::from_millis(500)));
        assert_eq!(results[&ids[1]].outcome, Outcome::Failed);
        let output = &results[&ids[1]].output;
        assert!(output.starts_with("assert 1 == 2\n"), "{output}");
        assert!(output.contains(">       assert 1 == 2"), "{output}");
    }

    #[test]
    fn test_lcov() {
        let coverage = parse_lcov(
            "SF:src/a.rs\nDA:1,3\nDA:2,0\nDA:3,0\nend_of_record\nSF:/abs/b.rs\nDA:7,1\n\
             end_of_record\nDA:9,1\n",
            Path::new("/project"),
        );
        assert_eq!(coverage.len(), 2);
        assert_eq!(percentage(&coverage[Path::new("/project/src/a.rs")]), 33);
        assert_eq!(percentage(&coverage[Path::new("/abs/b.rs")]), 100);
    }
}
