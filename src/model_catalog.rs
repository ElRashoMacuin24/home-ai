use crate::config::{escape_role_tokens, ModelFormat};
use anyhow::{Context, Result};
use home_ai_llm::{ChatMessage, LlamaCppBackend};

const INKLING_ANSWER_PREFIX: &str =
    "<|message_model|><|content_thinking|><|end_message|><|message_model|><|content_text|>";

/// If this is an Inkling prompt, report whether it already opens an answer.
/// Inkling's template can leave the assistant turn entirely to the sampler.
pub(crate) fn prepare_inkling_answer(prompt: &mut String) -> Option<bool> {
    if !prompt.contains("<|message_user|><|content_text|>") {
        return None;
    }
    let trimmed = prompt.trim_end();
    if trimmed.ends_with("<|end_message|>") {
        prompt.truncate(trimmed.len());
        prompt.push_str(INKLING_ANSWER_PREFIX);
    }
    Some(prompt.trim_end().ends_with("<|content_text|>"))
}

pub(crate) async fn render(
    backend: &LlamaCppBackend,
    system: &str,
    user: &str,
    format: ModelFormat,
) -> Result<String> {
    match format {
        ModelFormat::ChatMl => Ok(format!(
            "<|im_start|>system\n{}<|im_end|>\n<|im_start|>user\n{}<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n",
            escape_role_tokens(system), escape_role_tokens(user)
        )),
        ModelFormat::ServerTemplate => backend.apply_template(&[
            ChatMessage { role: "system", content: system.into() },
            ChatMessage { role: "user", content: escape_role_tokens(user).into_owned() },
        ]).await.context("apply the selected model's chat template"),
    }
}
