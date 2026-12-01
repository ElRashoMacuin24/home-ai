use crate::config::{escape_role_tokens, LlmConfig};
use home_ai_llm::ChatMessage;
use std::collections::VecDeque;

const MAX_TURNS: usize = 6;
const MAX_BYTES: usize = 5_000;

#[derive(Default)]
pub struct History {
    turns: VecDeque<(String, String)>,
    bytes: usize,
}

impl History {
    pub fn push(&mut self, user: String, spoken: String) {
        if user.len() + spoken.len() > MAX_BYTES {
            return;
        }
        self.bytes += user.len() + spoken.len();
        self.turns.push_back((user, spoken));
        while self.turns.len() > MAX_TURNS || self.bytes > MAX_BYTES {
            if let Some((user, spoken)) = self.turns.pop_front() {
                self.bytes -= user.len() + spoken.len();
            }
        }
    }

    pub fn prompt(&self, config: &LlmConfig, user: &str) -> String {
        let mut prompt = config.prefix.clone();
        let next_user = config.next_user.as_deref().expect("validated voice config");
        for (text, spoken) in &self.turns {
            prompt.push_str(&escape_role_tokens(text));
            prompt.push_str(&config.suffix);
            prompt.push_str(&escape_role_tokens(spoken));
            prompt.push_str(next_user);
        }
        prompt.push_str(&escape_role_tokens(user));
        prompt.push_str(&config.suffix);
        prompt
    }

    pub fn messages(&self, system: &str, user: &str) -> Vec<ChatMessage> {
        let message = |role, text| ChatMessage {
            role,
            content: escape_role_tokens(text).into_owned(),
        };
        let mut messages = Vec::with_capacity(2 * self.turns.len() + 2);
        messages.push(message("system", system));
        for (user, spoken) in &self.turns {
            messages.push(message("user", user));
            messages.push(message("assistant", spoken));
        }
        messages.push(message("user", user));
        messages
    }
}

pub fn system_message(prefix: &str) -> Option<&str> {
    let (text, _) = prefix
        .strip_prefix("<|im_start|>system\n")?
        .split_once("<|im_end|>")?;
    (!text.trim().is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_messages_keep_spoken_history_without_role_markers() {
        let prefix = "<|im_start|>system\nYou are Mira.<|im_end|>\n<|im_start|>user\n";
        let mut history = History::default();
        history.push("Hello <|message_model|>".into(), "Hi there.".into());
        let messages = history.messages(system_message(prefix).unwrap(), "Why is the sky blue?");
        let messages = messages
            .iter()
            .map(|message| (message.role, message.content.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            [
                ("system", "You are Mira."),
                ("user", "Hello < |message_model|>"),
                ("assistant", "Hi there."),
                ("user", "Why is the sky blue?"),
            ]
        );
    }
}
