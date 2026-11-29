//! Initial message composition for non-interactive runs.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitialMessageResult {
    pub initial_message: Option<String>,
}

/// Combine stdin content, @file text, and the first CLI message into a single
/// initial prompt (the first message is consumed from `messages` in place).
pub fn build_initial_message(
    messages: &mut Vec<String>,
    file_text: Option<&str>,
    stdin_content: Option<&str>,
) -> InitialMessageResult {
    let mut parts: Vec<String> = Vec::new();
    if let Some(stdin_content) = stdin_content {
        parts.push(stdin_content.to_string());
    }
    if let Some(file_text) = file_text.filter(|text| !text.is_empty()) {
        parts.push(file_text.to_string());
    }
    if let Some(first) = messages.first() {
        parts.push(first.clone());
        messages.remove(0);
    }
    InitialMessageResult {
        initial_message: (!parts.is_empty()).then(|| parts.join("\n\n")),
    }
}
