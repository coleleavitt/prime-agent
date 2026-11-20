//! CLI parsing (the deterministic half of the driver's argument surface).

use serde::{Deserialize, Serialize};

use super::{DEFAULT_MODEL, DEFAULT_WIDTH, MAX_WIDTH, ReferenceFactoryKind};

/// The eval configuration: the flags the driver runs with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FactoryEvalConfig {
    pub model: String,
    pub factories: Vec<ReferenceFactoryKind>,
    pub width: u64,
    pub trials: u64,
    pub timeout_minutes: u64,
    pub out_dir: String,
}

impl Default for FactoryEvalConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_MODEL.to_string(),
            factories: ReferenceFactoryKind::selections().to_vec(),
            width: DEFAULT_WIDTH,
            trials: 1,
            timeout_minutes: 20,
            out_dir: String::new(),
        }
    }
}

/// The CLI parser's failure modes.
#[derive(Debug, Clone, PartialEq)]
pub enum EvalArgsError {
    /// `--help` / `-h`: print the usage note, exit 0.
    Help,
    /// Any other parse failure: print the message, exit 1. A parse error
    /// must fail BEFORE any token is spent.
    Message(String),
}

/// Parse the driver's arguments. Integer flags accept only exactly
/// representable positive integers (integer parsing rejects the
/// TS-era `1e100`-style float spellings and out-of-range values, so a
/// huge trial count or timeout fails the parse instead of producing an
/// unbounded loop or an unusable budget), `--width` clamps to
/// [`MAX_WIDTH`], an unknown factory fails the parse (never silently
/// running the defaults), and an explicitly empty `--factories` value
/// fails too (the accepted review fix: `--factories ""` used to fall back
/// to the token-spending defaults).
///
/// # Errors
///
/// Returns [`EvalArgsError::Help`] for `--help`/`-h` and
/// [`EvalArgsError::Message`] for any invalid input.
pub fn parse_eval_args(argv: &[String]) -> Result<FactoryEvalConfig, EvalArgsError> {
    let mut config = FactoryEvalConfig::default();
    let mut index = 0;
    let take_value = |index: &mut usize, flag: &str| -> Result<String, EvalArgsError> {
        *index += 1;
        argv.get(*index)
            .cloned()
            .ok_or_else(|| EvalArgsError::Message(format!("Missing value for {flag}")))
    };
    // Integer flags accept only exactly representable positive integers
    // (integer parsing rejects the TS-era `1e100`-style float spellings and
    // out-of-range values, so a huge trial count or timeout fails the parse
    // instead of producing an unbounded loop or an unusable budget),
    // `--width` clamps to [`MAX_WIDTH`], an unknown factory fails the
    // parse (never silently running the defaults), and an explicitly empty
    // `--factories` value fails too (the accepted review fix:
    // `--factories ""` used to fall back to the token-spending defaults).
    let positive_integer = |flag: &str, raw: &str| -> Result<u64, EvalArgsError> {
        raw.parse::<u64>()
            .ok()
            .filter(|value| *value >= 1)
            .ok_or_else(|| {
                EvalArgsError::Message(format!("{flag} requires a positive integer, got {raw}"))
            })
    };
    while index < argv.len() {
        let flag = argv[index].as_str();
        match flag {
            "--help" | "-h" => return Err(EvalArgsError::Help),
            "--model" => config.model = take_value(&mut index, flag)?,
            "--out" => config.out_dir = take_value(&mut index, flag)?,
            "--trials" => config.trials = positive_integer(flag, &take_value(&mut index, flag)?)?,
            "--timeout-minutes" => {
                config.timeout_minutes = positive_integer(flag, &take_value(&mut index, flag)?)?;
            }
            "--width" => {
                let parsed = positive_integer(flag, &take_value(&mut index, flag)?)?;
                if parsed < 2 {
                    return Err(EvalArgsError::Message(format!(
                        "{flag} requires an integer >= 2, got {parsed}"
                    )));
                }
                config.width = parsed.min(MAX_WIDTH);
            }
            "--factories" => {
                let raw = take_value(&mut index, flag)?;
                let names: Vec<String> = raw
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .collect();
                // A typo must fail before any token is spent, not silently
                // run the defaults; an explicitly empty selection fails the
                // same way (the accepted review fix).
                let mut selected: Vec<ReferenceFactoryKind> = Vec::new();
                for name in &names {
                    match ReferenceFactoryKind::parse(name) {
                        Ok(kind) if !kind.is_probe() => selected.push(kind),
                        Ok(probe) => {
                            // A probe runs automatically once per sweep and
                            // has no baseline arm — selecting one would
                            // panic the baseline build, so the flag rejects
                            // it with the selections list.
                            let known: Vec<&str> = ReferenceFactoryKind::selections()
                                .map(ReferenceFactoryKind::as_str)
                                .to_vec();
                            return Err(EvalArgsError::Message(format!(
                                "{} is a probe, not a selectable factory; the probes run \
                                 automatically once per sweep (the selections are: {})",
                                probe.as_str(),
                                known.join(", ")
                            )));
                        }
                        Err(unknown) => {
                            let known: Vec<&str> = ReferenceFactoryKind::selections()
                                .map(ReferenceFactoryKind::as_str)
                                .to_vec();
                            return Err(EvalArgsError::Message(format!(
                                "Unknown factory in --factories: {unknown} (known: {})",
                                known.join(", ")
                            )));
                        }
                    }
                }
                if selected.is_empty() {
                    return Err(EvalArgsError::Message(format!(
                        "{flag} requires at least one factory name, got {raw:?}"
                    )));
                }
                config.factories = selected;
            }
            other => return Err(EvalArgsError::Message(format!("Unknown argument: {other}"))),
        }
        index += 1;
    }
    if config.out_dir.is_empty() {
        config.out_dir = "factory-dag-eval-reports".to_string();
    }
    Ok(config)
}
