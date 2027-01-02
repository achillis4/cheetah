use std::{ops::Range, sync::LazyLock};

use anyhow::{Context as _, Result, bail};
use collections::HashSet;
use fancy_regex::{Captures, Regex};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use util::ResultExt as _;

/// Finds errors and warnings in a task's output, so that they show in the Problems list.
/// Either the name of a built-in matcher, such as `$rustc`, `$gcc`, `$tsc`, `$eslint-stylish` or `$go`,
/// or a matcher in the format of VS Code's `problemMatcher`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ProblemMatcherTemplate {
    Named(String),
    Custom(Box<CustomProblemMatcher>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CustomProblemMatcher {
    /// A built-in matcher to start from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Running a task replaces the earlier problems with the same owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Shown next to the message, such as `mypy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The severity of problems whose text doesn't give one: `error` (default), `warning` or `info`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    /// Which files get the problems: `allDocuments` (default), or `closedDocuments` to leave out
    /// open files that a language server already checks.
    #[serde(default, alias = "applyTo", skip_serializing_if = "Option::is_none")]
    pub apply_to: Option<String>,
    /// `absolute`, `relative` or `autoDetect`, or one of the last two with the directory that
    /// the file names are relative to.
    #[serde(
        default,
        alias = "fileLocation",
        skip_serializing_if = "Option::is_none"
    )]
    pub file_location: Option<FileLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<PatternTemplate>,
    /// For tasks that keep running and check again after every change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<BackgroundTemplate>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum FileLocation {
    Kind(String),
    Directory(String, String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PatternTemplate {
    /// The name of a built-in matcher whose pattern to use.
    Named(String),
    Line(ProblemPattern),
    /// One pattern for each line of a problem that takes several lines.
    Lines(Vec<ProblemPattern>),
}

/// The numbers are the groups of the regular expression that hold each part.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProblemPattern {
    pub regexp: String,
    /// `location` (default), or `file` for problems without a line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<usize>,
    /// A group that holds `line`, `line,column` or `line,column,endLine,endColumn`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    #[serde(default, alias = "endLine", skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    #[serde(default, alias = "endColumn", skip_serializing_if = "Option::is_none")]
    pub end_column: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<usize>,
    /// On the last of several patterns: match it for as many lines as possible, each one a problem.
    #[serde(default, rename = "loop", skip_serializing_if = "std::ops::Not::not")]
    pub repeat: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BackgroundTemplate {
    /// Matches the line that starts a new check, which makes the earlier problems obsolete.
    #[serde(
        default,
        alias = "beginsPattern",
        skip_serializing_if = "Option::is_none"
    )]
    pub begins_pattern: Option<BackgroundPattern>,
    /// Matches the line that ends a check. A background task is ready once it shows up.
    #[serde(
        default,
        alias = "endsPattern",
        skip_serializing_if = "Option::is_none"
    )]
    pub ends_pattern: Option<BackgroundPattern>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum BackgroundPattern {
    Regexp(String),
    Object { regexp: String },
}

impl BackgroundPattern {
    fn regexp(&self) -> &str {
        match self {
            Self::Regexp(regexp) | Self::Object { regexp } => regexp,
        }
    }
}

impl ProblemMatcherTemplate {
    pub fn with_directory_mapped(
        mut self,
        map: impl FnOnce(&str) -> Option<String>,
    ) -> Option<Self> {
        if let Self::Custom(matcher) = &mut self
            && let Some(FileLocation::Directory(_, directory)) = &mut matcher.file_location
        {
            // Relative directories start from the one that the task runs in.
            *directory = map(&directory.replace("${cwd}", "."))?;
        }
        Some(self)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum OneOrMany {
    Many(Vec<ProblemMatcherTemplate>),
    One(ProblemMatcherTemplate),
}

pub(crate) fn deserialize_problem_matchers<'de, D>(
    deserializer: D,
) -> Result<Vec<ProblemMatcherTemplate>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Option::<OneOrMany>::deserialize(deserializer)? {
        Some(OneOrMany::Many(matchers)) => matchers,
        Some(OneOrMany::One(matcher)) => vec![matcher],
        None => Vec::new(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProblemSeverity {
    Error,
    Warning,
    Info,
}

impl ProblemSeverity {
    fn parse(text: &str) -> Option<Self> {
        match text.to_lowercase().as_str() {
            "error" | "e" => Some(Self::Error),
            "warning" | "warn" | "w" => Some(Self::Warning),
            "info" | "i" | "hint" | "note" => Some(Self::Info),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Problem {
    /// As in the output: absolute, or relative to a directory that the output doesn't give.
    pub file: String,
    /// Zero-based lines and columns.
    pub range: Range<(u32, u32)>,
    pub severity: ProblemSeverity,
    pub code: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct ProblemMatcher {
    pub owner: String,
    pub source: Option<String>,
    pub only_closed_files: bool,
    /// The directory that relative file names start from, if the matcher gives one.
    pub directory: Option<String>,
    severity: ProblemSeverity,
    patterns: Vec<(Regex, ProblemPattern)>,
    begins: Option<Regex>,
    ends: Option<Regex>,
}

/// The parts of a problem found so far, in one or more lines.
#[derive(Clone, Default)]
struct Parts {
    file: Option<String>,
    location: Option<String>,
    line: Option<String>,
    column: Option<String>,
    end_line: Option<String>,
    end_column: Option<String>,
    severity: Option<String>,
    code: Option<String>,
    message: Option<String>,
}

impl Parts {
    fn add(&mut self, pattern: &ProblemPattern, captures: &Captures<str>) {
        for (part, group) in [
            (&mut self.file, pattern.file),
            (&mut self.location, pattern.location),
            (&mut self.line, pattern.line),
            (&mut self.column, pattern.column),
            (&mut self.end_line, pattern.end_line),
            (&mut self.end_column, pattern.end_column),
            (&mut self.severity, pattern.severity),
            (&mut self.code, pattern.code),
            (&mut self.message, pattern.message),
        ] {
            if let Some(text) = group
                .and_then(|group| captures.get(group))
                .map(|text| text.as_str().trim())
                .filter(|text| !text.is_empty())
            {
                *part = Some(text.to_string());
            }
        }
    }

    fn range(&self, file_only: bool) -> Option<Range<(u32, u32)>> {
        if file_only {
            return Some((0, 0)..(0, 0));
        }
        let numbers = match &self.location {
            Some(location) => location
                .split(',')
                .map(|number| number.trim().parse::<u32>().ok())
                .collect::<Vec<_>>(),
            None => [&self.line, &self.column, &self.end_line, &self.end_column]
                .into_iter()
                .map(|number| number.as_ref().and_then(|number| number.parse().ok()))
                .collect(),
        };
        let number = |index: usize| {
            numbers
                .get(index)
                .copied()
                .flatten()
                .map(|number: u32| number.saturating_sub(1))
        };
        let line = number(0)?;
        let Some(column) = number(1) else {
            return Some((line, 0)..(number(2).unwrap_or(line), u32::MAX));
        };
        let start = (line, column);
        let end = match (number(2), number(3)) {
            (Some(end_line), Some(end_column)) => (end_line, end_column),
            (Some(end_line), None) => (end_line, u32::MAX),
            (None, Some(end_column)) => (line, end_column),
            (None, None) => start,
        };
        Some(start..end.max(start))
    }
}

impl ProblemMatcher {
    pub fn new(template: &ProblemMatcherTemplate) -> Result<Self> {
        match template {
            ProblemMatcherTemplate::Named(name) => built_in(name),
            ProblemMatcherTemplate::Custom(custom) => Self::from_custom(custom),
        }
    }

    fn from_custom(custom: &CustomProblemMatcher) -> Result<Self> {
        let mut matcher = match (&custom.base, &custom.pattern) {
            (Some(base), _) => built_in(base)?,
            (None, None) => bail!("a problem matcher needs a \"pattern\" or a \"base\""),
            (None, Some(_)) => Self {
                owner: "external".to_string(),
                source: None,
                only_closed_files: false,
                directory: None,
                severity: ProblemSeverity::Error,
                patterns: Vec::new(),
                begins: None,
                ends: None,
            },
        };
        match &custom.pattern {
            Some(PatternTemplate::Named(name)) => matcher.patterns = built_in(name)?.patterns,
            Some(PatternTemplate::Line(pattern)) => {
                matcher.patterns = compile_patterns(std::slice::from_ref(pattern))?
            }
            Some(PatternTemplate::Lines(patterns)) => {
                matcher.patterns = compile_patterns(patterns)?
            }
            None => {}
        }
        if let Some(owner) = &custom.owner {
            matcher.owner = owner.clone();
        }
        if let Some(source) = &custom.source {
            matcher.source = Some(source.clone());
        }
        if let Some(severity) = &custom.severity {
            matcher.severity = ProblemSeverity::parse(severity)
                .with_context(|| format!("unknown severity {severity:?}"))?;
        }
        if let Some(apply_to) = &custom.apply_to {
            matcher.only_closed_files = apply_to == "closedDocuments";
        }
        if let Some(FileLocation::Directory(_, directory)) = &custom.file_location {
            matcher.directory = Some(directory.clone());
        }
        if let Some(background) = &custom.background {
            matcher.begins = background
                .begins_pattern
                .as_ref()
                .map(|pattern| compile(pattern.regexp()))
                .transpose()?;
            matcher.ends = background
                .ends_pattern
                .as_ref()
                .map(|pattern| compile(pattern.regexp()))
                .transpose()?;
        }
        Ok(matcher)
    }

    pub fn ends_pattern(&self) -> Option<&Regex> {
        self.ends.as_ref()
    }

    /// The problems in the output so far, without repetitions.
    pub fn problems(&self, output: &str) -> Vec<Problem> {
        let lines = output
            .lines()
            .map(|line| line.trim_end())
            .collect::<Vec<_>>();
        let first = self
            .begins
            .as_ref()
            .and_then(|begins| {
                lines
                    .iter()
                    .rposition(|line| begins.is_match(line).unwrap_or(false))
            })
            .map_or(0, |index| index + 1);

        let mut seen = HashSet::default();
        let mut problems = Vec::new();
        let mut rest = lines.get(first..).unwrap_or_default();
        while !rest.is_empty() {
            let (found, used) = self.match_lines(rest).unwrap_or((Vec::new(), 1));
            problems.extend(
                found
                    .into_iter()
                    .filter(|problem| seen.insert(problem.clone())),
            );
            rest = rest.get(used.max(1)..).unwrap_or_default();
        }
        problems
    }

    /// Matches the patterns against the first lines, one line each.
    fn match_lines(&self, lines: &[&str]) -> Option<(Vec<Problem>, usize)> {
        let file_only = self
            .patterns
            .first()
            .is_some_and(|(_, pattern)| pattern.kind.as_deref() == Some("file"));
        let mut parts = Parts::default();
        let mut problems = Vec::new();
        let mut used = 0;
        for (regex, pattern) in &self.patterns {
            // Backtracking too much counts as no match.
            let captures = regex.captures(lines.get(used).copied()?).ok().flatten()?;
            used += 1;
            if !pattern.repeat {
                parts.add(pattern, &captures);
                continue;
            }
            let shared = parts.clone();
            parts.add(pattern, &captures);
            while let Some(captures) = lines
                .get(used)
                .copied()
                .and_then(|line| regex.captures(line).ok().flatten())
            {
                used += 1;
                let mut next = shared.clone();
                next.add(pattern, &captures);
                problems.extend(self.problem(std::mem::replace(&mut parts, next), file_only));
            }
        }
        problems.extend(self.problem(parts, file_only));
        Some((problems, used))
    }

    fn problem(&self, parts: Parts, file_only: bool) -> Option<Problem> {
        Some(Problem {
            range: parts.range(file_only)?,
            severity: parts
                .severity
                .as_deref()
                .and_then(ProblemSeverity::parse)
                .unwrap_or(self.severity),
            file: parts.file?,
            code: parts.code,
            message: parts.message?,
        })
    }
}

fn compile(regexp: &str) -> Result<Regex> {
    Regex::new(regexp).with_context(|| format!("invalid regular expression {regexp:?}"))
}

fn compile_patterns(patterns: &[ProblemPattern]) -> Result<Vec<(Regex, ProblemPattern)>> {
    let Some((last, others)) = patterns.split_last() else {
        bail!("the \"pattern\" of a problem matcher is empty");
    };
    if others.iter().any(|pattern| pattern.repeat) {
        bail!("only the last pattern of a problem matcher can have \"loop\"");
    }
    others
        .iter()
        .chain([last])
        .map(|pattern| Ok((compile(&pattern.regexp)?, pattern.clone())))
        .collect()
}

fn built_in(name: &str) -> Result<ProblemMatcher> {
    static BUILT_IN: LazyLock<Vec<(&'static str, ProblemMatcher)>> =
        LazyLock::new(built_in_matchers);
    let plain_name = name.strip_prefix('$').unwrap_or(name);
    BUILT_IN
        .iter()
        .find(|(name, _)| *name == plain_name)
        .map(|(_, matcher)| matcher.clone())
        .with_context(|| format!("unknown problem matcher {name:?}"))
}

/// The matchers of VS Code and of its C++ and Rust extensions.
fn built_in_matchers() -> Vec<(&'static str, ProblemMatcher)> {
    const LOCATION: &str = r"(\d+|\d+,\d+|\d+,\d+,\d+,\d+)";
    const TSC_BEGINS: &str = r"^\s*(?:message TS6032:|\[?\D*.{1,2}[:.].{1,2}[:.].{1,2}\D*(├\D*\d{1,2}\D+┤)?(?:\]| -)) (Starting compilation in watch mode|File change detected\. Starting incremental compilation)\.\.\.";

    let line = |regexp: &str, groups: ProblemPattern| {
        vec![ProblemPattern {
            regexp: regexp.to_string(),
            ..groups
        }]
    };
    let located = |file, location, severity, code, message| ProblemPattern {
        file: Some(file),
        location: Some(location),
        severity,
        code: Some(code),
        message: Some(message),
        ..ProblemPattern::default()
    };
    let microsoft = |prefix: &str| {
        line(
            &format!(r"^(\S.*)\({LOCATION}\):\s+(error|warning|info)\s+({prefix}\d+)\s*:\s*(.*)$"),
            located(1, 2, Some(3), 4, 5),
        )
    };
    let rustc = || {
        vec![
            ProblemPattern {
                regexp: r"^(warning|warn|error)(?:\[(.*?)\])?: (.*)$".to_string(),
                severity: Some(1),
                code: Some(2),
                message: Some(3),
                ..ProblemPattern::default()
            },
            ProblemPattern {
                regexp: r"^[\s\->=]*(.*?):(\d*):(\d*)\s*$".to_string(),
                file: Some(1),
                line: Some(2),
                column: Some(3),
                ..ProblemPattern::default()
            },
        ]
    };
    let tsc = || {
        line(
            r"^([^\s].*)[\(:](\d+)[,:](\d+)(?:\):\s+|\s+-\s+)(error|warning|info)\s+TS(\d+)\s*:\s*(.*)$",
            ProblemPattern {
                file: Some(1),
                line: Some(2),
                column: Some(3),
                severity: Some(4),
                code: Some(5),
                message: Some(6),
                ..ProblemPattern::default()
            },
        )
    };
    let below_file_name = |file: &str, problem: &str, groups: ProblemPattern| {
        vec![
            ProblemPattern {
                regexp: file.to_string(),
                file: Some(1),
                ..ProblemPattern::default()
            },
            ProblemPattern {
                regexp: problem.to_string(),
                repeat: true,
                ..groups
            },
        ]
    };

    let mut matchers = Vec::new();
    let mut add = |name: &'static str,
                   owner: &str,
                   source: &str,
                   only_closed_files: bool,
                   patterns: Vec<ProblemPattern>,
                   begins: Option<&str>| {
        let patterns = compile_patterns(&patterns);
        let begins = begins.map(compile).transpose();
        match (patterns, begins) {
            (Ok(patterns), Ok(begins)) => matchers.push((
                name,
                ProblemMatcher {
                    owner: owner.to_string(),
                    source: Some(source.to_string()),
                    only_closed_files,
                    directory: None,
                    severity: ProblemSeverity::Error,
                    patterns,
                    begins,
                    // What `tsc --watch` prints after each check.
                    ends: (name == "tsc-watch")
                        .then(|| compile(r"Watching for file changes\.").log_err())
                        .flatten(),
                },
            )),
            (Err(error), _) | (_, Err(error)) => {
                log::error!("problem matcher {name}: {error:#}")
            }
        }
    };

    add("rustc", "rustc", "rustc", false, rustc(), None);
    add(
        "rustc-watch",
        "rustc",
        "rustc",
        false,
        rustc(),
        Some(r"^\[Running\b"),
    );
    add(
        "gcc",
        "cpp",
        "gcc",
        false,
        line(
            r"^(.*?):(\d+):(\d*):?\s+(?:fatal\s+)?(warning|error):\s+(.*)$",
            ProblemPattern {
                file: Some(1),
                line: Some(2),
                column: Some(3),
                severity: Some(4),
                message: Some(5),
                ..ProblemPattern::default()
            },
        ),
        None,
    );
    add("tsc", "typescript", "ts", true, tsc(), None);
    add(
        "tsc-watch",
        "typescript",
        "ts",
        true,
        tsc(),
        Some(TSC_BEGINS),
    );
    add(
        "gulp-tsc",
        "typescript",
        "ts",
        true,
        line(
            &format!(r"^([^\s].*)\({LOCATION}\):\s+(\d+)\s+(.*)$"),
            located(1, 2, None, 3, 4),
        ),
        None,
    );
    add(
        "eslint-compact",
        "eslint",
        "eslint",
        false,
        line(
            r"^(.+):\sline\s(\d+),\scol\s(\d+),\s(Error|Warning|Info)\s-\s(.+)\s\((.+)\)$",
            ProblemPattern {
                file: Some(1),
                line: Some(2),
                column: Some(3),
                severity: Some(4),
                message: Some(5),
                code: Some(6),
                ..ProblemPattern::default()
            },
        ),
        None,
    );
    add(
        "eslint-stylish",
        "eslint",
        "eslint",
        false,
        below_file_name(
            r"^((?:[a-zA-Z]:)*[./\\]+.*?)$",
            r"^\s+(\d+):(\d+)\s+(error|warning|info)\s+(.+?)(?:\s\s+(.*))?$",
            ProblemPattern {
                line: Some(1),
                column: Some(2),
                severity: Some(3),
                message: Some(4),
                code: Some(5),
                ..ProblemPattern::default()
            },
        ),
        None,
    );
    add(
        "jshint",
        "jshint",
        "jshint",
        false,
        line(
            r"^(.*):\s+line\s+(\d+),\s+col\s+(\d+),\s(.+?)(?:\s+\((\w)(\d+)\))?$",
            ProblemPattern {
                file: Some(1),
                line: Some(2),
                column: Some(3),
                message: Some(4),
                severity: Some(5),
                code: Some(6),
                ..ProblemPattern::default()
            },
        ),
        None,
    );
    add(
        "jshint-stylish",
        "jshint",
        "jshint",
        false,
        below_file_name(
            r"^(.+)$",
            r"^\s+line\s+(\d+)\s+col\s+(\d+)\s+(.+?)(?:\s+\((\w)(\d+)\))?$",
            ProblemPattern {
                line: Some(1),
                column: Some(2),
                message: Some(3),
                severity: Some(4),
                code: Some(5),
                ..ProblemPattern::default()
            },
        ),
        None,
    );
    add(
        "go",
        "go",
        "go",
        false,
        line(
            r"^([^:]*: )?((.:)?[^:]*):(\d+)(:(\d+))?: (.*)$",
            ProblemPattern {
                file: Some(2),
                line: Some(4),
                column: Some(6),
                message: Some(7),
                ..ProblemPattern::default()
            },
        ),
        None,
    );
    add(
        "msCompile",
        "msCompile",
        "cpp",
        false,
        line(
            &format!(
                r"^\s*(?:\s*\d+>)?(\S.*?)(?:\({LOCATION}\))?\s*:\s+(?:(\S+)\s+)?((?:fatal +)?error|warning|info)\s+(\w+\d+)?\s*:\s*(.*)$"
            ),
            located(1, 2, Some(4), 5, 6),
        ),
        None,
    );
    add("cpp", "cpp", "cpp", false, microsoft("C"), None);
    add("csc", "csharp", "csharp", false, microsoft("CS"), None);
    add("vb", "vb", "vb", false, microsoft("BC"), None);
    add(
        "lessc",
        "lessc",
        "less",
        false,
        line(
            r"(.*)\sin\s(.*)\son line\s(\d+),\scolumn\s(\d+)",
            ProblemPattern {
                message: Some(1),
                file: Some(2),
                line: Some(3),
                column: Some(4),
                ..ProblemPattern::default()
            },
        ),
        None,
    );
    matchers
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn summary(name: &str, output: &str) -> Vec<String> {
        let matcher =
            ProblemMatcher::new(&ProblemMatcherTemplate::Named(name.to_string())).unwrap();
        matcher.problems(output).iter().map(describe).collect()
    }

    fn describe(problem: &Problem) -> String {
        let Range { start, end } = problem.range;
        let end = if end.1 == u32::MAX {
            format!("{}:end", end.0)
        } else {
            format!("{}:{}", end.0, end.1)
        };
        format!(
            "{:?} {} {}:{}-{end} {} [{}]",
            problem.severity,
            problem.file,
            start.0,
            start.1,
            problem.message,
            problem.code.as_deref().unwrap_or_default()
        )
    }

    #[test]
    fn test_every_built_in_matcher_compiles() {
        for name in [
            "rustc",
            "rustc-watch",
            "gcc",
            "tsc",
            "tsc-watch",
            "gulp-tsc",
            "eslint-compact",
            "eslint-stylish",
            "jshint",
            "jshint-stylish",
            "go",
            "msCompile",
            "cpp",
            "csc",
            "vb",
            "lessc",
        ] {
            built_in(&format!("${name}")).unwrap();
        }
        assert!(built_in("$nothing").is_err());
    }

    #[test]
    fn test_rustc() {
        let output = "
   Compiling demo v0.1.0 (/demo)
warning: unused variable: `x`
 --> src/main.rs:2:9
  |
2 |     let x = 1;
  |         ^ help: try ignoring the field: `_x`

error[E0308]: mismatched types
  --> src/lib.rs:12:5
   |
warning: unused variable: `x`
 --> src/main.rs:2:9
warning: `demo` (bin \"demo\") generated 1 warning
error: could not compile `demo` (bin \"demo\") due to 1 previous error; 1 warning emitted
";
        assert_eq!(
            summary("$rustc", output),
            [
                "Warning src/main.rs 1:8-1:8 unused variable: `x` []",
                "Error src/lib.rs 11:4-11:4 mismatched types [E0308]",
            ]
        );
    }

    #[test]
    fn test_gcc_and_mypy() {
        let output = "
main.c: In function ‘main’:
main.c:3:12: error: ‘y’ undeclared (first use in this function)
/usr/src/a.c:10:1: warning: control reaches end of non-void function [-Wreturn-type]
b.c:1:10: fatal error: nothing.h: No such file or directory
lib.py:7: error: Incompatible return value type  [return-value]
";
        assert_eq!(
            summary("$gcc", output),
            [
                "Error main.c 2:11-2:11 ‘y’ undeclared (first use in this function) []",
                "Warning /usr/src/a.c 9:0-9:0 control reaches end of non-void function [-Wreturn-type] []",
                "Error b.c 0:9-0:9 nothing.h: No such file or directory []",
                "Error lib.py 6:0-6:end Incompatible return value type  [return-value] []",
            ]
        );
    }

    #[test]
    fn test_several_problems_below_a_file_name() {
        let output = "
/demo/a.js
  1:7   error    'a' is never used  no-unused-vars
  2:1   warning  Unexpected console statement  no-console

/demo/b.js
  9:3  error  Parsing failed

✖ 3 problems (2 errors, 1 warning)
";
        assert_eq!(
            summary("$eslint-stylish", output),
            [
                "Error /demo/a.js 0:6-0:6 'a' is never used [no-unused-vars]",
                "Warning /demo/a.js 1:0-1:0 Unexpected console statement [no-console]",
                "Error /demo/b.js 8:2-8:2 Parsing failed []",
            ]
        );
    }

    #[test]
    fn test_watching_forgets_the_problems_of_the_previous_run() {
        let output = "
[10:11:12 AM] Starting compilation in watch mode...

src/a.ts(1,2): error TS2322: Old.
[10:11:14 AM] Found 1 error. Watching for file changes.
[10:12:12 AM] File change detected. Starting incremental compilation...
src/b.ts:3:4 - error TS2304: New.
";
        assert_eq!(
            summary("$tsc-watch", output),
            ["Error src/b.ts 2:3-2:3 New. [2304]"]
        );
        assert_eq!(summary("$tsc", output).len(), 2);
    }

    #[test]
    fn test_go_and_microsoft() {
        assert_eq!(
            summary(
                "$go",
                "# demo\n./main.go:5:2: undefined: foo\nvet: ./b.go:7: bad"
            ),
            [
                "Error ./main.go 4:1-4:1 undefined: foo []",
                "Error ./b.go 6:0-6:end bad []",
            ]
        );
        assert_eq!(
            summary(
                "$msCompile",
                "1>c:\\demo\\a.cpp(3,4,5,6): error C2065: 'x': undeclared identifier"
            ),
            ["Error c:\\demo\\a.cpp 2:3-4:5 'x': undeclared identifier [C2065]"]
        );
    }

    #[test]
    fn test_custom_matcher_in_the_format_of_vs_code() {
        let template: ProblemMatcherTemplate = serde_json::from_str(
            r#"{
                "owner": "checker",
                "source": "check",
                "severity": "warning",
                "applyTo": "closedDocuments",
                "fileLocation": ["relative", "/demo/app"],
                "pattern": {
                    "regexp": "^(.*)@(\\d+)-(\\d+) (.*)$",
                    "file": 1, "line": 2, "endLine": 3, "message": 4
                },
                "background": {
                    "activeOnStart": true,
                    "beginsPattern": { "regexp": "^again$" },
                    "endsPattern": "^done$"
                }
            }"#,
        )
        .unwrap();
        let matcher = ProblemMatcher::new(&template).unwrap();
        assert_eq!(matcher.owner, "checker");
        assert_eq!(matcher.source.as_deref(), Some("check"));
        assert_eq!(matcher.directory.as_deref(), Some("/demo/app"));
        assert!(matcher.only_closed_files);
        assert_eq!(
            matcher
                .problems("x@1-1 old\nagain\nx@3-5 new\ndone")
                .iter()
                .map(describe)
                .collect::<Vec<_>>(),
            ["Warning x 2:0-4:end new []"]
        );

        for broken in [
            r#"{ "owner": "nothing to match" }"#,
            r#"{ "pattern": [] }"#,
            r#"{ "pattern": { "regexp": "(" } }"#,
            r#"{ "base": "$nothing" }"#,
            r#"{ "pattern": [{ "regexp": "a", "loop": true }, { "regexp": "b" }] }"#,
        ] {
            let template = serde_json::from_str(broken).unwrap();
            assert!(ProblemMatcher::new(&template).is_err(), "{broken}");
        }
    }
}
