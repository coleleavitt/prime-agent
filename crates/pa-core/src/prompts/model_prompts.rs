//! Per-model system-prompt additions: a TOML rule map from model selectors to markdown files.
//! Shipped rules run before the user's `<agent_dir>/model-prompts.toml` rules; any problem in
//! either layer disables all additions for the session and is reported, never blocking.

use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path};

use pa_types::session::CustomMessage;
use serde::Deserialize;

pub const MODEL_PROMPTS_TOML: &str = include_str!("layers/model_prompts.toml");

const MODEL_PROMPT_FILES: &[(&str, &str)] = &[(
    "bash-over-subprocess.md",
    include_str!("layers/bash-over-subprocess.md"),
)];

const USER_MODEL_PROMPTS_TOML: &str = "model-prompts.toml";

/// `display: true` rows of this type are dropped from LLM context by `messages::convert_to_llm`.
pub const MODEL_PROMPT_ERROR_CUSTOM_TYPE: &str = "model_prompt_error";

const SHIPPED_SOURCE: &str = "shipped model_prompts.toml";

/// `extras` is `None` whenever `errors` is non-empty.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ModelPromptResolution {
    pub extras: Option<String>,
    pub errors: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    r#match: Vec<String>,
    files: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelPromptsDoc {
    #[serde(default)]
    rule: Vec<Rule>,
}

struct ParsedRule {
    patterns: Vec<globset::GlobMatcher>,
    files: Vec<String>,
}

fn compile_pattern(pattern: &str) -> Result<globset::GlobMatcher, String> {
    globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .case_insensitive(true)
        .build()
        .map_err(|error| format!("pattern {pattern:?}: {error}"))
        .map(|glob| glob.compile_matcher())
}

fn parse_layer(toml_text: &str, source: &str) -> (Vec<ParsedRule>, Vec<String>) {
    let doc = match toml::from_str::<ModelPromptsDoc>(toml_text) {
        Ok(doc) => doc,
        Err(error) => return (Vec::new(), vec![format!("{source}: {error}")]),
    };
    let mut rules = Vec::new();
    let mut errors = Vec::new();
    for rule in doc.rule {
        let mut patterns = Vec::new();
        for pattern in rule.r#match {
            match compile_pattern(&pattern) {
                Ok(matcher) => patterns.push(matcher),
                Err(error) => errors.push(format!("{source}: {error}")),
            }
        }
        let mut files = Vec::new();
        for name in rule.files {
            if Path::new(&name).components().all(|c| {
                !matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            }) {
                // Normalize equivalent spellings before resolution and deduplication.
                let normalized = Path::new(&name)
                    .components()
                    .filter(|component| !matches!(component, Component::CurDir))
                    .map(|component| component.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                files.push(normalized);
            } else {
                errors.push(format!(
                    "{source}: file {name:?} must be a relative path inside the agent directory"
                ));
            }
        }
        rules.push(ParsedRule { patterns, files });
    }
    (rules, errors)
}

/// Strips a trailing `:<level>` only when it parses as a thinking level, mirroring the model
/// parser.
fn selector_segments(selector: &str) -> Vec<&str> {
    let selector = match selector.rsplit_once(':') {
        Some((prefix, suffix)) if crate::models::resolver::is_valid_thinking_level(suffix) => {
            prefix
        }
        _ => selector,
    };
    selector.split('/').collect()
}

fn rule_applies(rule: &ParsedRule, segments: &[&str]) -> bool {
    rule.patterns.iter().any(|matcher| {
        (1..=segments.len())
            .any(|count| matcher.is_match(segments[segments.len() - count..].join("/")))
    })
}

// Check the file type before opening: opening a FIFO can wait forever for a writer.
fn read_regular_file(path: &Path) -> io::Result<String> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    std::fs::read_to_string(path)
}

fn resolve_layer_files(
    rules: &[ParsedRule],
    source: &str,
    agent_dir: &Path,
    shipped_files: &[(&str, &str)],
    contents: &mut BTreeMap<String, String>,
) -> Vec<String> {
    let mut errors = Vec::new();
    for rule in rules {
        for name in &rule.files {
            if contents.contains_key(name) {
                continue;
            }
            let user_file = agent_dir.join(name);
            let content = user_file.canonicalize().and_then(|resolved| {
                let root = agent_dir.canonicalize()?;
                if !resolved.starts_with(root) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "file resolves outside the agent directory",
                    ));
                }
                read_regular_file(&resolved)
            });
            match content {
                Ok(content) => {
                    contents.insert(name.clone(), content);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if let Some((_, content)) = shipped_files
                        .iter()
                        .find(|(shipped_name, _)| shipped_name == &name.as_str())
                    {
                        contents.insert(name.clone(), (*content).to_string());
                    } else {
                        errors.push(format!("{source}: missing file {name:?}"));
                    }
                }
                Err(error) => {
                    errors.push(format!("{source}: {}: {error}", user_file.display()));
                }
            }
        }
    }
    errors
}

fn resolve_model_prompts(
    selector: Option<&str>,
    shipped_toml: &str,
    shipped_files: &[(&str, &str)],
    agent_dir: &Path,
) -> ModelPromptResolution {
    // Both layers are validated regardless; the selector only gates which
    // rules match, so `prime-agent prompt` with no `--model` still reports
    // a broken map.
    let segments = selector.map(selector_segments);
    let mut errors = Vec::new();

    let (shipped_rules, mut layer_errors) = parse_layer(shipped_toml, SHIPPED_SOURCE);
    errors.append(&mut layer_errors);
    let user_path = agent_dir.join(USER_MODEL_PROMPTS_TOML);
    let user_layer = user_path.display().to_string();
    let user_rules = match read_regular_file(&user_path) {
        Ok(text) => {
            let (rules, mut layer_errors) = parse_layer(&text, &user_layer);
            errors.append(&mut layer_errors);
            rules
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            errors.push(format!("{}: {error}", user_path.display()));
            Vec::new()
        }
    };

    let mut contents: BTreeMap<String, String> = BTreeMap::new();
    for (rules, source) in [
        (&shipped_rules, SHIPPED_SOURCE),
        (&user_rules, user_layer.as_str()),
    ] {
        errors.extend(resolve_layer_files(
            rules,
            source,
            agent_dir,
            shipped_files,
            &mut contents,
        ));
    }
    if !errors.is_empty() {
        return ModelPromptResolution {
            extras: None,
            errors,
        };
    }

    let mut included: Vec<&str> = Vec::new();
    for rule in shipped_rules.iter().chain(user_rules.iter()) {
        if segments
            .as_deref()
            .is_some_and(|segments| rule_applies(rule, segments))
        {
            for name in &rule.files {
                if !included.contains(&name.as_str()) {
                    included.push(name.as_str());
                }
            }
        }
    }
    let parts = included
        .iter()
        .map(|name| contents[*name].trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>();
    let extras = (!parts.is_empty()).then(|| parts.join("\n\n"));
    ModelPromptResolution { extras, errors }
}

#[must_use]
pub fn load_model_prompts(selector: Option<&str>, agent_dir: &Path) -> ModelPromptResolution {
    resolve_model_prompts(selector, MODEL_PROMPTS_TOML, MODEL_PROMPT_FILES, agent_dir)
}

#[must_use]
pub fn model_prompt_error_message(errors: &[String]) -> CustomMessage {
    let list = errors
        .iter()
        .map(|error| format!("- {error}"))
        .collect::<Vec<_>>()
        .join("\n");
    CustomMessage {
        custom_type: MODEL_PROMPT_ERROR_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(format!(
            "[model-prompt-error]\n\nPer-model system prompt additions were not applied:\n{list}"
        )),
        display: true,
        details: None,
        timestamp: crate::session_engine::refine::now_millis(),
        rest: serde_json::Map::default(),
    }
}
