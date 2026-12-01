//! Pending definition proposals: a change to a skill or teammate the user
//! owns, waiting for the user to accept or reject it. One JSON file each in
//! `<agent dir>/definition-proposals/`; a proposal expires after
//! [`PROPOSAL_TTL_DAYS`] days unanswered.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::{DefinitionKind, SaveError, Saved, scan};

/// The proposals directory inside the agent directory.
pub const PROPOSALS_DIR: &str = "definition-proposals";

/// How long a proposal waits for an answer.
pub const PROPOSAL_TTL_DAYS: u64 = 14;

/// One proposed change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Proposal {
    pub id: String,
    pub kind: DefinitionKind,
    pub name: String,
    /// The definition file the change is for.
    pub path: PathBuf,
    /// The file's text when the change was proposed; `None` for a new
    /// definition. Accepting checks the file still holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_text: Option<String>,
    /// The proposed file text, whole.
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Who proposed it: `refinement:<id>` or `session:<id>`.
    pub source: String,
    pub created_at: String,
    /// Unix seconds after which the proposal is dropped.
    pub expires_at: u64,
}

fn dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join(PROPOSALS_DIR)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Record a proposal to change `name` (at `path`) to `text`. The text must
/// pass the safety scan: a proposal is something the user can accept.
///
/// # Errors
///
/// [`SaveError::Blocked`] when the scan blocks the text; [`SaveError::Io`]
/// when the proposal cannot be written.
pub fn create(
    agent_dir: &Path,
    kind: DefinitionKind,
    name: &str,
    path: &Path,
    text: &str,
    reason: Option<&str>,
    source: &str,
) -> Result<Proposal, SaveError> {
    let findings = scan::scan(text);
    if findings
        .iter()
        .any(|finding| finding.severity == scan::Severity::Block)
    {
        return Err(SaveError::Blocked(findings));
    }
    let id = format!(
        "{}-{}",
        super::file_stem(name),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let proposal = Proposal {
        id,
        kind,
        name: name.to_string(),
        path: path.to_path_buf(),
        base_text: std::fs::read_to_string(path).ok(),
        text: text.to_string(),
        reason: reason.map(str::to_string),
        source: source.to_string(),
        created_at: crate::session::manager::format_iso_now(),
        expires_at: now_secs() + PROPOSAL_TTL_DAYS * 24 * 60 * 60,
    };
    let io = |error: std::io::Error| SaveError::Io(format!("proposal for {name}: {error}"));
    std::fs::create_dir_all(dir(agent_dir)).map_err(io)?;
    let json = serde_json::to_string_pretty(&proposal)
        .map_err(|error| SaveError::Io(error.to_string()))?;
    std::fs::write(dir(agent_dir).join(format!("{}.json", proposal.id)), json).map_err(io)?;
    Ok(proposal)
}

/// The pending proposals, oldest first; expired ones are removed.
#[must_use]
pub fn list(agent_dir: &Path) -> Vec<Proposal> {
    let now = now_secs();
    let mut proposals: Vec<Proposal> = std::fs::read_dir(dir(agent_dir))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let proposal: Proposal =
                serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
            if proposal.expires_at <= now {
                let _ = std::fs::remove_file(&path);
                return None;
            }
            Some(proposal)
        })
        .collect();
    proposals.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    proposals
}

/// The pending proposal `id`.
#[must_use]
pub fn get(agent_dir: &Path, id: &str) -> Option<Proposal> {
    list(agent_dir)
        .into_iter()
        .find(|proposal| proposal.id == id)
}

/// Whether the definition file changed since the proposal was made.
#[must_use]
pub fn is_stale(proposal: &Proposal) -> bool {
    std::fs::read_to_string(&proposal.path).ok() != proposal.base_text
}

/// Accept proposal `id`: save its text (scan, history, write) and drop it.
/// A file that changed since the proposal was made is refused unless
/// `force`.
///
/// # Errors
///
/// Why it was not saved: no such proposal, a stale file, a blocked scan,
/// or an I/O failure.
pub fn accept(agent_dir: &Path, id: &str, force: bool) -> Result<Saved, String> {
    let proposal = get(agent_dir, id).ok_or_else(|| format!("no pending proposal {id}"))?;
    if !force && is_stale(&proposal) {
        return Err(format!(
            "{} changed after this was proposed; review it again (prime-agent proposals show {id}) and accept with --force to replace that change",
            proposal.path.display()
        ));
    }
    let saved = super::save(
        agent_dir,
        proposal.kind,
        &proposal.name,
        &proposal.path,
        &proposal.text,
        "proposal",
        proposal.reason.as_deref(),
    )
    .map_err(|error| error.to_string())?;
    let _ = std::fs::remove_file(dir(agent_dir).join(format!("{id}.json")));
    Ok(saved)
}

/// Reject proposal `id`: drop it without changing anything.
///
/// # Errors
///
/// No such proposal, or its file cannot be removed.
pub fn reject(agent_dir: &Path, id: &str) -> Result<(), String> {
    get(agent_dir, id).ok_or_else(|| format!("no pending proposal {id}"))?;
    std::fs::remove_file(dir(agent_dir).join(format!("{id}.json")))
        .map_err(|error| error.to_string())
}
