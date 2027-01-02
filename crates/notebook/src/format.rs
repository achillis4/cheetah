//! The `.ipynb` file format (nbformat 4). What isn't understood is kept as it was.

use anyhow::{Context as _, Result};
use serde::Serialize as _;
use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellKind {
    Code,
    Markdown,
    Raw,
}

#[derive(Clone, Debug)]
pub struct Cell {
    pub kind: CellKind,
    pub source: String,
    pub outputs: Vec<Value>,
    pub execution_count: Option<u64>,
    /// Everything else in the cell, such as its metadata and id.
    rest: Map<String, Value>,
}

impl Cell {
    pub fn new(kind: CellKind, with_id: bool) -> Self {
        let mut rest = Map::new();
        if with_id {
            let id = uuid::Uuid::new_v4().simple().to_string();
            rest.insert("id".into(), json!(id.get(..8).unwrap_or(&id)));
        }
        rest.insert("metadata".into(), json!({}));
        Self {
            kind,
            source: String::new(),
            outputs: Vec::new(),
            execution_count: None,
            rest,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Notebook {
    pub cells: Vec<Cell>,
    rest: Map<String, Value>,
}

/// Text is either a string or a list of lines, each keeping its newline.
pub fn joined(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(lines) => lines.iter().filter_map(Value::as_str).collect(),
        _ => String::new(),
    }
}

fn split(text: &str) -> Value {
    text.split_inclusive('\n').collect::<Vec<_>>().into()
}

impl Notebook {
    pub fn empty() -> Self {
        let mut rest = Map::new();
        rest.insert("metadata".into(), json!({}));
        rest.insert("nbformat".into(), 4.into());
        rest.insert("nbformat_minor".into(), 5.into());
        Self {
            cells: vec![Cell::new(CellKind::Code, true)],
            rest,
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        // An empty file is a notebook that hasn't been written yet.
        if text.trim().is_empty() {
            return Ok(Self::empty());
        }
        let Value::Object(mut rest) =
            serde_json::from_str(text).context("the notebook isn't valid JSON")?
        else {
            anyhow::bail!("the notebook isn't a JSON object");
        };
        anyhow::ensure!(
            rest.get("nbformat").and_then(Value::as_u64) == Some(4),
            "only version 4 notebooks are supported"
        );
        let Some(Value::Array(cells)) = rest.shift_remove("cells") else {
            anyhow::bail!("the notebook has no cells");
        };
        let cells = cells
            .into_iter()
            .map(|cell| {
                let Value::Object(mut cell) = cell else {
                    anyhow::bail!("a cell isn't a JSON object");
                };
                let kind = match cell
                    .shift_remove("cell_type")
                    .as_ref()
                    .and_then(Value::as_str)
                {
                    Some("code") => CellKind::Code,
                    Some("markdown") => CellKind::Markdown,
                    Some("raw") => CellKind::Raw,
                    other => anyhow::bail!("unknown kind of cell: {other:?}"),
                };
                let source = cell
                    .shift_remove("source")
                    .map(|source| joined(&source))
                    .unwrap_or_default();
                let outputs = match cell.shift_remove("outputs") {
                    Some(Value::Array(outputs)) => outputs,
                    _ => Vec::new(),
                };
                let execution_count = cell
                    .shift_remove("execution_count")
                    .and_then(|count| count.as_u64());
                Ok(Cell {
                    kind,
                    source,
                    outputs,
                    execution_count,
                    rest: cell,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self { cells, rest })
    }

    /// Whether cells are expected to have ids, which came with version 4.5.
    pub fn has_ids(&self) -> bool {
        self.rest
            .get("nbformat_minor")
            .and_then(Value::as_u64)
            .is_some_and(|minor| minor >= 5)
    }

    /// Written as Jupyter writes it, so that saving changes only what was changed.
    pub fn serialize(&self) -> Result<String> {
        let cells = self
            .cells
            .iter()
            .map(|cell| {
                let mut fields = cell.rest.clone();
                let kind = match cell.kind {
                    CellKind::Code => "code",
                    CellKind::Markdown => "markdown",
                    CellKind::Raw => "raw",
                };
                fields.insert("cell_type".into(), kind.into());
                fields.insert("source".into(), split(&cell.source));
                if cell.kind == CellKind::Code {
                    fields.insert("execution_count".into(), cell.execution_count.into());
                    fields.insert("outputs".into(), cell.outputs.clone().into());
                }
                fields.sort_keys();
                Value::Object(fields)
            })
            .collect::<Vec<_>>();
        let mut whole = self.rest.clone();
        whole.insert("cells".into(), cells.into());
        whole.sort_keys();
        let mut bytes = Vec::new();
        let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
        let mut serializer = serde_json::Serializer::with_formatter(&mut bytes, formatter);
        Value::Object(whole).serialize(&mut serializer)?;
        bytes.push(b'\n');
        Ok(String::from_utf8(bytes)?)
    }
}

/// What an output shows.
#[derive(Debug, PartialEq, Eq)]
pub enum Shown {
    Text {
        text: String,
        is_error: bool,
    },
    /// A PNG or JPEG picture, still base64.
    Image {
        png: bool,
        data: String,
    },
}

/// Removes the color codes that tracebacks come with.
fn plain(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character == '\u{1b}' {
            if characters.next() == Some('[') {
                for character in characters.by_ref() {
                    if ('@'..='~').contains(&character) {
                        break;
                    }
                }
            }
        } else if character == '\r' {
            // A progress bar redraws its line.
            if !characters.as_str().starts_with('\n') {
                let start = plain.rfind('\n').map_or(0, |index| index + 1);
                plain.truncate(start);
            }
        } else {
            plain.push(character);
        }
    }
    plain
}

pub fn shown(output: &Value) -> Option<Shown> {
    let text = |text: String, is_error| {
        Some(Shown::Text {
            text: plain(&text).trim_end().to_string(),
            is_error,
        })
    };
    match output.get("output_type")?.as_str()? {
        "stream" => text(
            joined(output.get("text")?),
            output.get("name").and_then(Value::as_str) == Some("stderr"),
        ),
        "error" => {
            let traceback = output
                .get("traceback")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            text(traceback, true)
        }
        "execute_result" | "display_data" => {
            let data = output.get("data")?;
            for (kind, png) in [("image/png", true), ("image/jpeg", false)] {
                if let Some(image) = data.get(kind) {
                    return Some(Shown::Image {
                        png,
                        data: joined(image).split_whitespace().collect(),
                    });
                }
            }
            let readable = ["text/plain", "text/markdown", "text/html"]
                .iter()
                .find_map(|kind| data.get(*kind))?;
            text(joined(readable), false)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r##"{
 "cells": [
  {
   "cell_type": "markdown",
   "id": "a",
   "metadata": {},
   "source": [
    "# Title\n",
    "text"
   ]
  },
  {
   "cell_type": "code",
   "execution_count": 2,
   "id": "b",
   "metadata": {
    "tags": [
     "x"
    ]
   },
   "outputs": [
    {
     "name": "stdout",
     "output_type": "stream",
     "text": [
      "1\n"
     ]
    }
   ],
   "source": [
    "print(1)"
   ]
  }
 ],
 "metadata": {
  "kernelspec": {
   "name": "python3"
  }
 },
 "nbformat": 4,
 "nbformat_minor": 5
}
"##;

    #[test]
    fn test_saving_keeps_the_file() {
        let notebook = Notebook::parse(FILE).unwrap();
        assert_eq!(notebook.cells.len(), 2);
        assert_eq!(notebook.cells[0].source, "# Title\ntext");
        assert_eq!(notebook.cells[1].execution_count, Some(2));
        assert!(notebook.has_ids());
        assert_eq!(notebook.serialize().unwrap(), FILE);
        assert!(Notebook::parse("{\"nbformat\": 3}").is_err());
        assert_eq!(Notebook::parse("").unwrap().cells.len(), 1);
    }

    #[test]
    fn test_outputs() {
        let text = |text: &str, is_error| {
            Some(Shown::Text {
                text: text.into(),
                is_error,
            })
        };
        assert_eq!(
            shown(&json!({"output_type": "stream", "name": "stderr", "text": "1%\r100%\r\nok\n"})),
            text("100%\nok", true)
        );
        assert_eq!(
            shown(&json!({"output_type": "error", "traceback": ["\u{1b}[0;31mBad\u{1b}[0m", "x"]})),
            text("Bad\nx", true)
        );
        assert_eq!(
            shown(
                &json!({"output_type": "display_data", "data": {"image/png": "aGk=\n", "text/plain": "<Figure>"}})
            ),
            Some(Shown::Image {
                png: true,
                data: "aGk=".into()
            })
        );
        assert_eq!(
            shown(
                &json!({"output_type": "execute_result", "data": {"text/plain": ["   a\n", "0  1"]}})
            ),
            text("   a\n0  1", false)
        );
    }
}
