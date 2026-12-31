//! Completions in `:dep` commands: crates by name, and the versions and features of one,
//! from crates.io.

use anyhow::{Context as _, Result};
use editor::Editor;
use futures::AsyncReadExt as _;
use gpui::{AppContext as _, Context, Entity, Task};
use http_client::{AsyncBody, HttpClient};
use language::{Anchor, Buffer, CodeLabel, ToOffset as _, ToPoint as _};
use project::{
    Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource,
    lsp_store::CompletionDocumentation,
};
use serde::Deserialize;
use std::{collections::BTreeMap, ops::Range, sync::Arc, time::Duration};

/// crates.io asks for no more than one request a second, so a request waits for typing to
/// pause. The editor drops the task when another character is typed.
const SEARCH_DELAY: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq)]
enum Subject {
    /// The name of a crate, and whether what follows says which version.
    Name {
        has_requirement: bool,
    },
    Version {
        name: String,
    },
    Feature {
        name: String,
    },
}

/// What can be completed on a line, and the part of the line it would replace.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Query {
    subject: Subject,
    typed: String,
    range: Range<usize>,
}

fn is_name_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '-' | '_')
}

impl Query {
    fn on_line(line: &str, cursor: usize) -> Option<Self> {
        let command = line.trim_start_matches(' ').strip_prefix(":dep ")?;
        let command_start = line.len() - command.trim_start().len();
        let before = line.get(command_start..cursor)?;
        let after = line.get(cursor..)?;
        let length_after = |is_part: fn(char) -> bool| {
            after
                .find(|character| !is_part(character))
                .unwrap_or(after.len())
        };

        let Some((name, requirement)) = before.split_once('=') else {
            // Otherwise it is a path, or finished.
            return before.chars().all(is_name_character).then(|| Self {
                subject: Subject::Name {
                    has_requirement: after.contains('='),
                },
                typed: before.to_string(),
                range: command_start..cursor + length_after(is_name_character),
            });
        };
        let name = name.trim().to_string();
        let quote = (requirement.matches('"').count() % 2 == 1)
            .then(|| requirement.rfind('"'))
            .flatten()?;
        let (before_quote, typed) = (requirement[..quote].trim_end(), &requirement[quote + 1..]);
        let key = |text: &str| {
            text.strip_suffix('=').map(|text| {
                text.trim_end()
                    .rsplit(|character| !is_name_character(character))
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
        };
        let list = before_quote
            .rfind('[')
            .filter(|opening| {
                before_quote
                    .rfind(']')
                    .is_none_or(|closing| closing < *opening)
            })
            .and_then(|opening| key(before_quote[..opening].trim_end()));
        let subject = if list.as_deref() == Some("features") {
            Subject::Feature { name }
        } else if before_quote.is_empty() || key(before_quote).as_deref() == Some("version") {
            Subject::Version { name }
        } else {
            return None;
        };
        let length_after = length_after(|character| {
            is_name_character(character) || matches!(character, '.' | '+' | '/')
        });
        Some(Self {
            subject,
            typed: typed.to_string(),
            range: cursor - typed.len()..cursor + length_after,
        })
    }

    /// The query at a position in a Rust cell, or `None` if it is not in a `:dep` command.
    fn at(buffer: &Buffer, position: Anchor) -> Option<Option<Self>> {
        if buffer.language()?.name() != "Rust" {
            return None;
        }
        let point = position.to_point(buffer);
        let line_start = language::Point::new(point.row, 0);
        let line_end = language::Point::new(point.row, buffer.line_len(point.row));
        let line = buffer
            .text_for_range(line_start..line_end)
            .collect::<String>();
        let is_command = line.trim_start_matches(' ').starts_with(":dep ")
            && line_start.to_offset(buffer)
                < super::rust_analysis::source::code_start(&buffer.text());
        is_command.then(|| Self::on_line(&line, point.column as usize))
    }
}

/// Whether typing this in a `:dep` command should bring up completions. `None` elsewhere.
pub(super) fn is_trigger(buffer: &Buffer, position: Anchor, text: &str) -> Option<bool> {
    let query = Query::at(buffer, position)?;
    Some(
        query.is_some()
            && text
                .chars()
                .all(|character| is_name_character(character) || matches!(character, '"' | '.')),
    )
}

/// Completes a `:dep` command. `None` anywhere else.
pub(super) fn completions(
    buffer: &Entity<Buffer>,
    position: Anchor,
    cx: &mut Context<Editor>,
) -> Option<Task<Result<Vec<CompletionResponse>>>> {
    let snapshot = buffer.read(cx).snapshot();
    let Some(query) = Query::at(buffer.read(cx), position)? else {
        return Some(Task::ready(Ok(Vec::new())));
    };
    let line_start = language::Point::new(position.to_point(&snapshot).row, 0).to_offset(&snapshot);
    let http_client = cx.http_client();
    let delay = cx.background_executor().timer(SEARCH_DELAY);
    Some(cx.background_spawn(async move {
        delay.await;
        let suggestions = suggestions(&query, http_client.as_ref()).await?;
        let replace_range = snapshot.anchor_before(line_start + query.range.start)
            ..snapshot.anchor_after(line_start + query.range.end);
        let completions = suggestions
            .into_iter()
            .enumerate()
            .map(|(index, suggestion)| Completion {
                replace_range: replace_range.clone(),
                new_text: suggestion.new_text,
                label: CodeLabel::new(
                    format!("{} {}", suggestion.name, suggestion.detail)
                        .trim_end()
                        .to_string(),
                    0..suggestion.name.len(),
                    Vec::new(),
                ),
                documentation: suggestion
                    .description
                    .map(|text| CompletionDocumentation::MultiLinePlainText(text.into())),
                // The only one that says where it belongs. Otherwise the menu is alphabetical,
                // with version 0.10 above 0.9 but below 0.2.
                source: CompletionSource::Dap {
                    sort_text: format!("{index:05}"),
                },
                icon_path: None,
                icon_color: None,
                match_start: Some(replace_range.start),
                snippet_deduplication_key: None,
                insert_text_mode: None,
                confirm: None,
                group: None,
            })
            .collect();
        Ok(vec![CompletionResponse {
            completions,
            display_options: CompletionDisplayOptions::default(),
            // Another letter can bring up crates that were not among the first results.
            is_incomplete: matches!(query.subject, Subject::Name { .. }),
        }])
    }))
}

#[derive(Debug, PartialEq)]
struct Suggestion {
    name: String,
    new_text: String,
    detail: String,
    description: Option<String>,
}

#[derive(Deserialize)]
struct SearchResults {
    crates: Vec<FoundCrate>,
}

#[derive(Deserialize)]
struct FoundCrate {
    name: String,
    max_stable_version: Option<String>,
    max_version: String,
    description: Option<String>,
}

/// A line of the index that Cargo uses, which has one for every version.
#[derive(Deserialize)]
struct IndexEntry {
    vers: String,
    yanked: bool,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    features2: Option<BTreeMap<String, Vec<String>>>,
}

async fn suggestions(query: &Query, http_client: &dyn HttpClient) -> Result<Vec<Suggestion>> {
    match &query.subject {
        Subject::Name { has_requirement } => {
            if query.typed.is_empty() {
                return Ok(Vec::new());
            }
            let url = format!(
                "https://crates.io/api/v1/crates?q={}&sort=downloads&per_page=50",
                query.typed
            );
            let results: SearchResults = serde_json::from_str(&get(&url, http_client).await?)?;
            // The search also finds crates that only mention the word.
            let normalized = |name: &str| name.to_lowercase().replace('_', "-");
            let typed = normalized(&query.typed);
            Ok(results
                .crates
                .into_iter()
                .filter(|found| normalized(&found.name).contains(&typed))
                .map(|found| {
                    let version = found.max_stable_version.unwrap_or(found.max_version);
                    Suggestion {
                        new_text: if *has_requirement {
                            found.name.clone()
                        } else {
                            format!("{} = \"{version}\"", found.name)
                        },
                        name: found.name,
                        detail: version,
                        description: found.description.map(|text| text.trim().to_string()),
                    }
                })
                .collect())
        }
        Subject::Version { name } => Ok(index(name, http_client)
            .await?
            .into_iter()
            .map(|entry| Suggestion {
                name: entry.vers.clone(),
                new_text: entry.vers,
                detail: String::new(),
                description: None,
            })
            .collect()),
        Subject::Feature { name } => {
            let Some(newest) = index(name, http_client).await?.into_iter().next() else {
                return Ok(Vec::new());
            };
            let mut features = newest.features;
            features.extend(newest.features2.unwrap_or_default());
            Ok(features
                .into_iter()
                .filter(|(name, _)| name != "default")
                .map(|(name, enables)| Suggestion {
                    new_text: name.clone(),
                    name,
                    detail: String::new(),
                    description: (!enables.is_empty())
                        .then(|| format!("Enables {}", enables.join(", "))),
                })
                .collect())
        }
    }
}

/// The versions of a crate that can be used, the newest first.
async fn index(name: &str, http_client: &dyn HttpClient) -> Result<Vec<IndexEntry>> {
    let name = name.to_lowercase();
    anyhow::ensure!(
        !name.is_empty() && name.is_ascii() && name.chars().all(is_name_character),
        "`{name}` is not the name of a crate"
    );
    let folder = match name.len() {
        1 => "1".to_string(),
        2 => "2".to_string(),
        3 => format!("3/{}", &name[..1]),
        _ => format!("{}/{}", &name[..2], &name[2..4]),
    };
    let url = format!("https://index.crates.io/{folder}/{name}");
    let entries = get(&url, http_client).await?;
    let mut entries = entries
        .lines()
        .filter_map(|line| serde_json::from_str::<IndexEntry>(line).ok())
        .filter(|entry| !entry.yanked)
        .collect::<Vec<_>>();
    // They are listed as they were published, and a fix to an old version may be the last.
    entries.sort_by_cached_key(|entry| std::cmp::Reverse(version_order(&entry.vers)));
    Ok(entries)
}

/// Orders versions, with those not meant for general use before all others.
fn version_order(version: &str) -> (bool, Vec<u64>, String) {
    let version = version.split('+').next().unwrap_or_default();
    let (numbers, pre_release) = version.split_once('-').unwrap_or((version, ""));
    (
        pre_release.is_empty(),
        numbers
            .split('.')
            .map(|number| number.parse().unwrap_or_default())
            .collect(),
        pre_release.to_string(),
    )
}

async fn get(url: &str, http_client: &dyn HttpClient) -> Result<String> {
    let mut response = http_client.get(url, AsyncBody::default(), true).await?;
    let mut body = String::new();
    response.body_mut().read_to_string(&mut body).await?;
    anyhow::ensure!(
        response.status().is_success(),
        "crates.io answered {}",
        response.status()
    );
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_client::{FakeHttpClient, Response};

    /// The query at the `|` in a line.
    fn query(line: &str) -> Option<(Subject, String)> {
        let cursor = line.find('|').unwrap();
        let line = line.replace('|', "");
        Query::on_line(&line, cursor).map(|query| (query.subject, line[query.range].to_string()))
    }

    #[test]
    fn test_what_is_being_typed() {
        let name = |has_requirement| Subject::Name { has_requirement };
        let version = || Subject::Version { name: "a-b".into() };
        let feature = || Subject::Feature { name: "a-b".into() };
        for (line, expected) in [
            (":dep ser|", Some((name(false), "ser"))),
            (":dep s|er = \"1\"", Some((name(true), "ser"))),
            (":dep |", Some((name(false), ""))),
            (":dep a-b = \"1.|2\"", Some((version(), "1.2"))),
            (":dep a-b = { version = \"|\" }", Some((version(), ""))),
            (
                ":dep a-b = { version = \"1\", features = [\"x\", \"y|\"] }",
                Some((feature(), "y")),
            ),
            (":dep a-b = { path = \"x|\" }", None),
            (":dep a-b = \"1\"|", None),
            (":dep ../fold|", None),
            (":de|p", None),
            ("let a|", None),
        ] {
            let expected = expected.map(|(subject, text)| (subject, text.to_string()));
            assert_eq!(query(line), expected, "{line}");
        }
    }

    fn answer(line: &str, url: &'static str, body: &'static str) -> Vec<Suggestion> {
        let client = FakeHttpClient::create(move |request| async move {
            assert_eq!(request.uri().to_string(), url);
            Ok(Response::builder().status(200).body(body.into())?)
        });
        let query =
            Query::on_line(line, line.find(['"', '|']).unwrap_or(line.len())).or_else(|| {
                let cursor = line.rfind('"').unwrap() + 1;
                Query::on_line(line, cursor)
            });
        smol::block_on(suggestions(&query.unwrap(), client.as_ref())).unwrap()
    }

    #[test]
    fn test_crates_are_found_by_name() {
        let found = answer(
            ":dep serde_j",
            "https://crates.io/api/v1/crates?q=serde_j&sort=downloads&per_page=50",
            r#"{ "crates": [
                { "name": "chrono", "max_stable_version": "1.0.0", "max_version": "1.0.0" },
                { "name": "serde-json", "max_stable_version": "1.0.9", "max_version": "2.0.0-a", "description": "JSON\n" },
                { "name": "serde_jx", "max_stable_version": null, "max_version": "0.1.0-a" }
            ] }"#,
        );
        assert_eq!(
            found
                .iter()
                .map(|found| found.new_text.as_str())
                .collect::<Vec<_>>(),
            ["serde-json = \"1.0.9\"", "serde_jx = \"0.1.0-a\""]
        );
        assert_eq!(found[0].description.as_deref(), Some("JSON"));
    }

    const INDEX: &str = concat!(
        "{\"vers\":\"0.9.0\",\"yanked\":false,\"features\":{}}\n",
        "{\"vers\":\"0.10.0\",\"yanked\":false,\"features\":{\"default\":[],\"std\":[]},\"features2\":{\"full\":[\"std\"]}}\n",
        "{\"vers\":\"0.11.0\",\"yanked\":true,\"features\":{}}\n",
        "{\"vers\":\"1.0.0-beta\",\"yanked\":false,\"features\":{}}\n",
        "{\"vers\":\"0.9.1\",\"yanked\":false,\"features\":{}}\n",
    );

    #[test]
    fn test_versions_come_newest_first() {
        let found = answer(
            ":dep rand = \"",
            "https://index.crates.io/ra/nd/rand",
            INDEX,
        );
        assert_eq!(
            found
                .iter()
                .map(|found| found.name.as_str())
                .collect::<Vec<_>>(),
            ["0.10.0", "0.9.1", "0.9.0", "1.0.0-beta"]
        );
    }

    #[test]
    fn test_features_are_those_of_the_newest_version() {
        let found = answer(
            ":dep syn = { features = [\"",
            "https://index.crates.io/3/s/syn",
            INDEX,
        );
        assert_eq!(
            found
                .iter()
                .map(|found| found.name.as_str())
                .collect::<Vec<_>>(),
            ["full", "std"]
        );
        assert_eq!(found[0].description.as_deref(), Some("Enables std"));
    }
}
