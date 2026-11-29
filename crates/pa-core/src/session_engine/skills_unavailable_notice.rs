//! The Python-skills-unavailable notice (`python_skills_unavailable`): a broken pre-imported
//! skill stays behind a placeholder that only raises on first call, so the bootstrap reports
//! failed imports through the marker line and the provisioner's `on_unavailable_skills` seam
//! hands them here — the model is told BEFORE it spends turns reading the skill's SKILL.md.

use pa_types::session::CustomMessage;

use crate::kernel::bootstrap::UnavailablePythonSkills;

pub const PYTHON_SKILLS_UNAVAILABLE_CUSTOM_TYPE: &str = "python_skills_unavailable";

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// The notice text: the `[python-skills-unavailable]` header, the
/// per-skill import errors, and the fix hint.
#[must_use]
pub fn notice_content(errors: &UnavailablePythonSkills) -> String {
    let mut lines = vec!["[python-skills-unavailable]".to_string(), String::new()];
    lines.push(
        "These installed Python skill modules failed to import into the Python kernel, so calling them raises an error:".to_string(),
    );
    for (name, error) in errors {
        lines.push(format!("- {name}: {error}"));
    }
    lines.push(String::new());
    lines.push(
        "Their shell command forms fail the same way. Fix the import error first (for example install the missing dependency with `uv pip install <pkg>` or reinstall the skill into the kernel venv), or use another approach.".to_string(),
    );
    lines.join("\n")
}

/// The next-turn notice row: display true, `details.skills` naming the failed imports;
/// the row rides the next admitted turn, after its prompt.
#[must_use]
pub fn notice_message(errors: &UnavailablePythonSkills) -> CustomMessage {
    CustomMessage {
        custom_type: PYTHON_SKILLS_UNAVAILABLE_CUSTOM_TYPE.to_string(),
        content: pa_types::ai::UserContent::Text(notice_content(errors)),
        display: true,
        details: Some(serde_json::json!({
            "skills": errors.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(),
        })),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}
